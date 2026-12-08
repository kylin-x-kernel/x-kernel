// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! ELF loading for user programs.

use alloc::{borrow::ToOwned, string::String, sync::Arc, vec, vec::Vec};
use core::{ffi::CStr, iter};

use filemap::{PrivateFileViewSpec, new_file_private_vma};
use kcred::{Cred, ExecIds, ExecSecurity, FileCapabilities, SECURITY_CAPABILITY_XATTR};
use kernel_elf_parser::{
    AuxEntry, AuxType, ElfError, ElfHeaders, ElfHeadersBuilder, app_stack_region_with_auxv,
};
use kerrno::{KError, KResult, LinuxError};
use khal::paging::{MappingFlags, PageSize};
use ksync::{Mutex, static_lock};
use kvfs::{
    Filename, LookupFlags, LookupIntent, MountFlags, NodePermission, NodeType, Path, Permission,
    VfsError, VfsFile, XattrName, dentry_open,
};
use memaddr::{MemoryAddr, PAGE_SIZE_4K, VirtAddr};
use memspace::{MmSpace, VmRuntimeRef};
use ouroboros::self_referencing;

use super::{
    elf_image::{ExecLayoutPlan, ValidatedElfImage},
    lru_cache::LruCache,
};

const SCRIPT_RECURSION_MAX: usize = 4;
const ELF_HEADER_READ_SIZE: usize = 4096;
const INTERPRETER_PATH_MAX: usize = 4096;

/// Conservative `AT_MINSIGSTKSZ` value (bytes). Upper bound on the signal
/// frame including FP/SIMD state on the supported 64-bit architectures; a
/// larger value only over-allocates the alternate signal stack, never
/// overflows it. Replace with an exact per-arch frame size when the signal
/// layout is finalized.
const MIN_SIGNAL_STACK_SIZE: usize = 8192;

pub(super) fn mapping_flags(flags: xmas_elf::program::Flags) -> MappingFlags {
    let mut mapping_flags = MappingFlags::USER;
    if flags.is_read() {
        mapping_flags |= MappingFlags::READ;
    }
    if flags.is_write() {
        mapping_flags |= MappingFlags::WRITE;
    }
    if flags.is_execute() {
        mapping_flags |= MappingFlags::EXECUTE;
    }
    mapping_flags
}

/// Converts raw auxv bytes into the flat `(type, value)` word sequence used by
/// `/proc/<pid>/auxv` and `PR_GET_AUXV`.
pub(super) fn auxv_bytes_to_words(auxv: &[u8]) -> Vec<u64> {
    auxv.chunks_exact(core::mem::size_of::<u64>())
        .map(|chunk| {
            u64::from_ne_bytes([
                chunk[0], chunk[1], chunk[2], chunk[3], chunk[4], chunk[5], chunk[6], chunk[7],
            ])
        })
        .collect()
}

fn open_exec_file(location: &Path, cred: Arc<Cred>) -> KResult<Arc<VfsFile>> {
    dentry_open(location.clone(), 0, cred)
}

/// Source of an executable image.
#[derive(Clone)]
pub enum ExecSource {
    /// Resolve the executable from the caller's current filesystem context.
    Path(String),
    /// Use an already-resolved VFS location as the executable.
    Resolved {
        /// Resolved executable location.
        location: Path,
        /// Display path used for process metadata and script argv rewriting.
        display_path: Option<String>,
    },
    /// Execute an already-open file (`execveat(AT_EMPTY_PATH)`, `fexecve`).
    ///
    /// The open backing file is used directly instead of reopening the recorded
    /// path, so an anonymous `memfd` or a file renamed after opening still
    /// executes as opened.
    File {
        /// The opened executable backing file.
        file: Arc<VfsFile>,
        /// Resolved location used for metadata and script resolution.
        location: Path,
        /// Display path used for process metadata and script argv rewriting.
        display_path: String,
    },
}

impl ExecSource {
    fn resolve(&self, cred: &Cred) -> KResult<(Path, String)> {
        match self {
            Self::Path(path) => {
                let fs_struct = kprocess::current_fs_context();
                let fs = fs_struct.lock();
                let location = Filename::new(path.as_str()).lookup_at(
                    fs.root(),
                    fs.pwd(),
                    LookupIntent::Exec,
                    LookupFlags::follow(),
                    cred,
                )?;
                location.permission(Permission::MAY_EXEC, cred)?;
                Ok((location, path.clone()))
            }
            Self::Resolved {
                location,
                display_path,
            } => {
                location.permission(Permission::MAY_EXEC, cred)?;
                let display_path = match display_path {
                    Some(path) => path.clone(),
                    None => location.absolute_path()?.as_str().to_owned(),
                };
                Ok((location.clone(), display_path))
            }
            Self::File {
                location,
                display_path,
                ..
            } => {
                location.permission(Permission::MAY_EXEC, cred)?;
                Ok((location.clone(), display_path.clone()))
            }
        }
    }
}

/// Exec-time facts the loader cannot observe without a current user thread.
///
/// `ksyscall` samples them on the calling thread; the loader's own unit tests
/// and kernel-side callers use [`ExecContext::default`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ExecContext {
    /// Whether `no_new_privs` leaves the set-ID identity change available.
    pub ids_allowed: bool,
    /// Whether another process shares the caller's filesystem context.
    pub fs_shared: bool,
}

impl Default for ExecContext {
    fn default() -> Self {
        Self {
            ids_allowed: true,
            fs_shared: false,
        }
    }
}

/// Owned exec request before executable resolution.
pub struct ExecRequest {
    source: ExecSource,
    args: Vec<String>,
    envs: Vec<String>,
    cred: Arc<Cred>,
    /// Whether `no_new_privs` leaves the set-ID sample available.
    ids_allowed: bool,
}

impl ExecRequest {
    /// Creates an exec request from a path string.
    pub fn from_path(
        path: impl Into<String>,
        args: Vec<String>,
        envs: Vec<String>,
        cred: Arc<Cred>,
    ) -> Self {
        Self {
            source: ExecSource::Path(path.into()),
            args,
            envs,
            cred,
            ids_allowed: true,
        }
    }

    /// Creates an exec request from an already-open executable file.
    ///
    /// Linux's `execveat(AT_EMPTY_PATH)` and glibc `fexecve` execute the file
    /// already open on a descriptor; the file is executed as opened rather than
    /// reoponed through its recorded path.
    pub fn from_file(
        file: Arc<VfsFile>,
        display_path: impl Into<String>,
        args: Vec<String>,
        envs: Vec<String>,
        cred: Arc<Cred>,
    ) -> Self {
        let location = file.path().clone();
        Self {
            source: ExecSource::File {
                file,
                location,
                display_path: display_path.into(),
            },
            args,
            envs,
            cred,
            ids_allowed: true,
        }
    }

    /// Creates an exec request from an already-resolved executable location.
    pub fn from_resolved(
        location: Path,
        args: Vec<String>,
        envs: Vec<String>,
        cred: Arc<Cred>,
    ) -> Self {
        Self {
            source: ExecSource::Resolved {
                location,
                display_path: None,
            },
            args,
            envs,
            cred,
            ids_allowed: true,
        }
    }

    /// Creates an exec request from a resolved executable plus display path.
    pub fn from_resolved_with_display(
        location: Path,
        display_path: String,
        args: Vec<String>,
        envs: Vec<String>,
        cred: Arc<Cred>,
    ) -> Self {
        Self {
            source: ExecSource::Resolved {
                location,
                display_path: Some(display_path),
            },
            args,
            envs,
            cred,
            ids_allowed: true,
        }
    }

    /// Records whether `no_new_privs` permits the set-ID sample.
    pub fn with_ids_allowed(mut self, allowed: bool) -> Self {
        self.ids_allowed = allowed;
        self
    }

    /// Returns the requested executable source.
    pub fn source(&self) -> &ExecSource {
        &self.source
    }

    /// Returns the owned argument vector.
    pub fn args(&self) -> &[String] {
        &self.args
    }

    /// Returns the owned environment vector.
    pub fn envs(&self) -> &[String] {
        &self.envs
    }

    /// Resolves the executable and creates a binprm object without mutating
    /// the target address space.
    ///
    /// # Errors
    ///
    /// Propagates VFS lookup, execute-permission, absolute-path reconstruction, and
    /// file-open errors. Both resolved and string sources undergo an execute
    /// permission check using the supplied credential snapshot. No address space is modified.
    pub fn prepare(self) -> KResult<BinPrm> {
        let (location, display_path) = self.source.resolve(&self.cred)?;
        // Linux `alloc_bprm()` → `do_open_execat()` reopens the executable
        // through its path, so an `O_PATH` descriptor — which carries no read
        // permission — still executes the file it names. A readable descriptor
        // keeps executing the file as opened, which is what makes a `memfd` or a
        // file renamed after opening execute the opened image.
        let executable = match &self.source {
            ExecSource::File { file, .. } if !file.is_path() => file.clone(),
            ExecSource::File { .. } | ExecSource::Path(_) | ExecSource::Resolved { .. } => {
                open_exec_file(&location, self.cred.clone())?
            }
        };
        Ok(BinPrm {
            location,
            executable,
            display_path,
            args: self.args,
            envs: self.envs,
            cred: self.cred,
            ids_allowed: self.ids_allowed,
        })
    }
}

/// Prepared executable image state.
pub struct BinPrm {
    location: Path,
    executable: Arc<VfsFile>,
    display_path: String,
    args: Vec<String>,
    envs: Vec<String>,
    cred: Arc<Cred>,
    ids_allowed: bool,
}

impl BinPrm {
    /// Returns the executable location.
    pub fn location(&self) -> &Path {
        &self.location
    }

    /// Returns the opened executable file.
    pub fn executable(&self) -> &Arc<VfsFile> {
        &self.executable
    }

    fn cred(&self) -> &Arc<Cred> {
        &self.cred
    }

    /// Returns whether the caller's `no_new_privs` state allowed the set-ID
    /// sample.
    pub(crate) fn ids_allowed(&self) -> bool {
        self.ids_allowed
    }

    /// Returns the display path used for argv/script reconstruction.
    pub fn display_path(&self) -> &str {
        &self.display_path
    }

    /// Returns the owned argument vector.
    pub fn args(&self) -> &[String] {
        &self.args
    }

    /// Returns the owned environment vector.
    pub fn envs(&self) -> &[String] {
        &self.envs
    }
}

/// Validated image and owned initial stack, ready to install into an empty user MM.
///
/// Executable/interpreter files remain pinned independently of the ELF cache.
/// Arguments, environment and execfn are encoded in the owned stack bytes.
/// This value holds no loader lock and does not refer to a target MM.
pub struct PreparedExecImage {
    executable: PreparedElfImage,
    interpreter: Option<PreparedElfImage>,
    layout: ExecLayoutPlan,
    stack_data: Vec<u8>,
    /// The auxiliary vector exactly as written on the initial stack, in
    /// `Elf_auxv_t` wire form and terminated by `AT_NULL`. `/proc/<pid>/auxv`
    /// republishes these bytes, as Linux does from `mm->saved_auxv`.
    auxv: Vec<u8>,
    entry: VirtAddr,
    user_sp: VirtAddr,
    /// Security metadata sampled from the final image before the admission
    /// guard is taken; sampling reads the attribute store and must not run
    /// while the process is marked in-exec.
    security: ExecSecurity,
    /// Pre-exec credential snapshot the transition preview runs on.
    cred: Arc<Cred>,
    args: Vec<String>,
    envs: Vec<String>,
    /// Display path recorded as `AT_EXECFN`.
    execfn: String,
    /// Context the current vectors were built for, if any.
    built_context: Option<ExecContext>,
    #[cfg(unittest)]
    partial_probe: Option<PartialInstallProbe>,
}

/// Request-local partial-install evidence; absent from non-unittest builds.
#[cfg(unittest)]
pub struct PartialInstallProbe {
    /// Counts successful arrivals after ELF mapping, before stack/heap mapping.
    pub hits: Arc<core::sync::atomic::AtomicUsize>,
    /// Observes borrowed mappings and schedules without reacquiring this MM.
    /// The peer must never require this MM mutex or an inverse lock.
    /// Captured request-local state owns the peer handshake and migration target.
    observe: kalloc_types::KBox<dyn Fn(&MmSpace) + Send + Sync>,
}

#[cfg(unittest)]
impl PartialInstallProbe {
    /// Prepares a request-local observer before irreversible exec operations.
    ///
    /// Requires sleepable, reclaim-safe task context without locks needed by
    /// reclaim. Returns `NoMemory` if owner allocation fails, dropping the
    /// captures without invoking the observer. Invocation and destruction must
    /// satisfy the captures' context requirements; invocation holds the target
    /// MM lock and must not reacquire it or introduce an inverse lock order.
    pub fn new(
        hits: Arc<core::sync::atomic::AtomicUsize>,
        observe: impl Fn(&MmSpace) + Send + Sync + 'static,
    ) -> KResult<Self> {
        Ok(Self {
            hits,
            observe: kalloc_types::KBox::new(observe)?,
        })
    }
}

#[cfg(unittest)]
impl PreparedExecImage {
    /// Selects a single partial-install failure for this owned image only.
    pub fn with_partial_install_probe(mut self, probe: PartialInstallProbe) -> Self {
        self.partial_probe = Some(probe);
        self
    }
}

impl PreparedExecImage {
    /// Returns the executable file pinned by this prepared image.
    ///
    /// Exec uses it to publish `/proc/<pid>/exe`; the pinned reference keeps the
    /// backing file alive independently of the ELF cache.
    pub fn executable_file(&self) -> Arc<VfsFile> {
        self.executable.cache_entry.borrow_file().clone()
    }

    /// Rebuilds the initial stack and vectors under the exec admission guard.
    ///
    /// The security metadata was sampled before the guard (the attribute store
    /// may sleep). Only the filesystem-sharing sample is taken from `context`,
    /// and it is the one the credential commit applies, so `AT_SECURE`,
    /// `AT_EUID`/`AT_EGID` and the installed credentials come from one
    /// transition preview. The caller commits the returned [`ExecSecurity`].
    pub fn finalize_stack(&mut self, context: ExecContext) -> KResult<ExecSecurity> {
        if self.built_context == Some(context) {
            return Ok(self.security);
        }
        let security = self.security;
        let mut preview = self.cred.prepare();
        let secure_exec =
            preview.apply_exec_with_security(!context.ids_allowed, context.fs_shared, security)?;
        let published_ids = ExecIds {
            euid: preview.euid(),
            egid: preview.egid(),
        };
        let auxv = initial_aux_vector(
            &self.executable.image,
            &self.layout,
            &self.cred,
            Some(published_ids),
            secure_exec,
        )?;
        let (user_sp, stack_data, auxv_bytes) =
            prepare_initial_stack(&self.args, &self.envs, &auxv, &self.execfn)?;
        self.user_sp = user_sp;
        self.stack_data = stack_data;
        self.auxv = auxv_bytes;
        self.built_context = Some(context);
        Ok(security)
    }

    /// Returns the auxiliary vector in `/proc/<pid>/auxv` wire form.
    pub fn auxv_bytes(&self) -> &[u8] {
        &self.auxv
    }

    /// Returns the exec-time auxv as the flat `(type, value)` word sequence
    /// reported by `/proc/<pid>/auxv` and `PR_GET_AUXV`.
    pub fn saved_aux_words(&self) -> Vec<u64> {
        auxv_bytes_to_words(&self.auxv)
    }
}

struct PreparedElfImage {
    cache_entry: Arc<ElfCacheEntry>,
    image: ValidatedElfImage,
}

impl PreparedElfImage {
    fn new(cache_entry: Arc<ElfCacheEntry>) -> KResult<Self> {
        let image =
            ValidatedElfImage::new(cache_entry.borrow_elf(), cache_entry.borrow_file().size())?;
        Ok(Self { cache_entry, image })
    }
}

fn map_elf(
    uspace: &mut MmSpace,
    load_bias: usize,
    prepared: &PreparedElfImage,
    view: Option<&PrivateFileViewSpec<'_>>,
) -> KResult {
    let file = prepared.cache_entry.borrow_file();

    for segment in prepared.image.segments() {
        let mapped_start = load_bias
            .checked_add(segment.mapping_start)
            .ok_or(KError::InvalidExecutable)?;
        let mapped_end = load_bias
            .checked_add(segment.mapping_end)
            .ok_or(KError::InvalidExecutable)?;
        debug!(
            "Mapping ELF segment: [{:#x?}, {:#x?}) flags: {}",
            mapped_start, mapped_end, segment.flags
        );

        let flags = mapping_flags(segment.flags);
        if !segment.has_file_data && segment.file_start >= file.size() {
            // Only discard the page prefix when it lies beyond EOF; an in-file
            // prefix may carry bytes from an earlier segment sharing this page.
            let start = VirtAddr::from_usize(mapped_start);
            uspace.map(
                start,
                segment.mapping_size(),
                flags,
                false,
                VmRuntimeRef::new_anon_private(start, PageSize::Size4K),
            )?;
            continue;
        }

        // PT_LOAD mappings follow the Linux rule that both VMA start and file
        // offset are aligned down to the page boundary. The page prefix before
        // `p_vaddr` still belongs to the mapped file object and must not be
        // silently zero-filled.
        let (vma, runtime) = new_file_private_vma(
            VirtAddr::from_usize(mapped_start),
            segment.mapping_size(),
            PageSize::Size4K,
            file.clone(),
            segment.file_start,
            Some(segment.file_data_end.min(file.size())),
            flags,
            view.cloned(),
        )?;
        uspace.map_runtime_vma(vma, false, runtime)?;
    }

    Ok(())
}

fn map_elf_error(err: ElfError) -> KError {
    debug!("Failed to parse ELF file: {err}");
    KError::InvalidExecutable
}

#[self_referencing]
struct ElfCacheEntry {
    file: Arc<VfsFile>,
    /// Content generation observed when these headers were parsed.
    generation: u64,
    data: Vec<u8>,
    #[borrows(data)]
    #[covariant]
    elf: ElfHeaders<'this>,
}

impl ElfCacheEntry {
    fn load_file(file: Arc<VfsFile>) -> KResult<Result<Self, Vec<u8>>> {
        let generation = file.path().inode().content_generation();
        let initial_size = usize::try_from(file.size().min(ELF_HEADER_READ_SIZE as u64))
            .map_err(|_| KError::InvalidExecutable)?;
        let mut data = vec![0; initial_size];
        read_exact_at(&file, &mut data, 0)?;
        match ElfCacheEntry::try_new_or_recover::<KError>(file.clone(), generation, data, |data| {
            let builder = ElfHeadersBuilder::new(data).map_err(map_elf_error)?;
            let range = builder.ph_range().map_err(map_elf_error)?;
            if range.end > file.size() {
                return Err(KError::InvalidExecutable);
            }
            let range_start =
                usize::try_from(range.start).map_err(|_| KError::InvalidExecutable)?;
            let range_end = usize::try_from(range.end).map_err(|_| KError::InvalidExecutable)?;
            if range_end <= data.len() {
                builder.build(&data[range_start..range_end])
            } else {
                let range_len = range_end
                    .checked_sub(range_start)
                    .ok_or(KError::InvalidExecutable)?;
                let mut buf = vec![0; range_len];
                read_exact_at(&file, &mut buf, range.start)?;
                builder.build(&buf)
            }
            .map_err(map_elf_error)
        }) {
            Ok(entry) => {
                #[cfg(feature = "tee_ta_sign")]
                {
                    tee_task_iface::tasign::verify_ta_elf_on_load_and_cache_ta_head(
                        entry.borrow_file(),
                    )
                    .map_err(|_err| KError::PermissionDenied)?;
                }
                Ok(Ok(entry))
            }
            Err((_, heads)) => Ok(Err(heads.data)),
        }
    }
}

fn read_exact_at(file: &VfsFile, output: &mut [u8], offset: u64) -> KResult {
    let mut position = offset;
    let mut filled = 0;
    while filled < output.len() {
        let read = file.read_from(&mut output[filled..], &mut position)?;
        if read == 0 {
            return Err(KError::InvalidExecutable);
        }
        filled = filled.checked_add(read).ok_or(KError::InvalidExecutable)?;
    }
    Ok(())
}

struct ElfLoader(LruCache<Arc<ElfCacheEntry>, 32>);
type CacheEntryResult = Result<Arc<ElfCacheEntry>, Vec<u8>>;
type PreparedImageResult = Result<PreparedExecImage, (BinPrm, Vec<u8>)>;

impl ElfLoader {
    const fn new() -> Self {
        Self(LruCache::new())
    }

    /// Returns the parsed entry for `file` at its current content generation.
    ///
    /// A writer can advance the generation between the probe, the header read
    /// and the lookup. Reload on a mismatch and only fail after repeated
    /// changes, so exec runs either a coherent generation or fails closed
    /// instead of mixing old headers with new bytes.
    fn load_entry(&mut self, file: Arc<VfsFile>) -> KResult<CacheEntryResult> {
        for _ in 0..4 {
            let generation = file.path().inode().content_generation();
            let path = file.path();
            let mut hit = None;
            if self.0.access(|entry| {
                let matches = entry.borrow_file().path().ptr_eq(path)
                    && *entry.borrow_generation() == generation;
                if matches {
                    hit = Some(entry.clone());
                }
                matches
            }) && let Some(entry) = hit
            {
                return Ok(Ok(entry));
            }
            match ElfCacheEntry::load_file(file.clone())? {
                Ok(entry) => {
                    let entry = Arc::new(entry);
                    if *entry.borrow_generation() == file.path().inode().content_generation() {
                        self.0.put(entry.clone());
                        return Ok(Ok(entry));
                    }
                }
                Err(data) => return Ok(Err(data)),
            }
        }
        Err(KError::InvalidExecutable)
    }

    fn interp_path(entry: &ElfCacheEntry) -> KResult<Option<String>> {
        let mut interpreters = entry
            .borrow_elf()
            .ph
            .iter()
            .filter(|header| header.get_type() == Ok(xmas_elf::program::Type::Interp));
        let Some(header) = interpreters.next() else {
            return Ok(None);
        };
        if interpreters.next().is_some() {
            return Err(KError::InvalidExecutable);
        }

        let path_len = usize::try_from(header.file_size).map_err(|_| KError::InvalidExecutable)?;
        if path_len == 0 || path_len > INTERPRETER_PATH_MAX {
            return Err(KError::InvalidExecutable);
        }
        let end = header
            .offset
            .checked_add(header.file_size)
            .ok_or(KError::InvalidExecutable)?;

        let file = entry.borrow_file();
        if end > file.size() {
            return Err(KError::InvalidExecutable);
        }
        let mut data = vec![0; path_len];
        read_exact_at(file, &mut data, header.offset)?;

        let ldso = CStr::from_bytes_with_nul(&data)
            .ok()
            .and_then(|cstr| cstr.to_str().ok())
            .ok_or(KError::InvalidExecutable)?;
        Ok(Some(ldso.to_owned()))
    }

    fn prepare_binprm(
        binprm: BinPrm,
        original_execfn: Option<&str>,
    ) -> KResult<PreparedImageResult> {
        let mut loader = ELF_LOADER.lock();
        let executable_entry = match loader.load_entry(binprm.executable().clone())? {
            Ok(entry) => entry,
            Err(data) => return Ok(Err((binprm, data))),
        };
        let interpreter_path = Self::interp_path(&executable_entry)?;
        let interpreter_entry = if let Some(ldso) = interpreter_path {
            debug!("Loading dynamic linker: {ldso}");
            let fs_struct = kprocess::current_fs_context();
            let fs = fs_struct.lock();
            let location = Filename::new(ldso.as_str()).lookup_at(
                fs.root(),
                fs.pwd(),
                LookupIntent::Exec,
                LookupFlags::follow(),
                binprm.cred(),
            )?;
            location.permission(Permission::MAY_EXEC, binprm.cred())?;
            let file = open_exec_file(&location, binprm.cred().clone())?;
            match loader.load_entry(file)? {
                Ok(entry) => Some(entry),
                Err(_) => return Err(KError::InvalidExecutable),
            }
        } else {
            None
        };
        drop(loader);

        let executable = PreparedElfImage::new(executable_entry)?;
        let interpreter = interpreter_entry.map(PreparedElfImage::new).transpose()?;
        let layout = ExecLayoutPlan::new(
            &executable.image,
            interpreter.as_ref().map(|interpreter| &interpreter.image),
        )?;
        let entry = exec_entry(&executable, interpreter.as_ref(), &layout)?;
        // Sample the executable's security metadata here, before the exec
        // admission guard is taken: reading `security.capability` can sleep on
        // the attribute store, which must not happen while the process is
        // marked in-exec.
        let ids_allowed = binprm.ids_allowed();
        let security = sample_exec_security(binprm.location(), binprm.cred(), ids_allowed)?;
        let mut prepared = PreparedExecImage {
            executable,
            interpreter,
            layout,
            stack_data: Vec::new(),
            auxv: Vec::new(),
            entry,
            user_sp: VirtAddr::from_usize(0),
            security,
            cred: binprm.cred().clone(),
            args: binprm.args().to_vec(),
            envs: binprm.envs().to_vec(),
            execfn: original_execfn.unwrap_or(binprm.display_path()).to_owned(),
            built_context: None,
            #[cfg(unittest)]
            partial_probe: None,
        };
        // Every caller reads a complete image from `prepare_user_app_request`,
        // including the kernel-side init loader that does not go through
        // `execve(2)`. The exec path re-finalizes under the admission guard;
        // `finalize_stack()` skips the rebuild when the context matches.
        prepared.finalize_stack(ExecContext::default())?;
        Ok(Ok(prepared))
    }
}

fn map_prepared_image(
    uspace: &mut MmSpace,
    prepared: &PreparedExecImage,
    view: Option<&PrivateFileViewSpec<'_>>,
) -> KResult {
    let executable_bias = prepared.layout.executable_bias();

    ksignal::map_signal_trampoline(uspace)?;

    // The built-in vDSO is mapped at the fixed address published as
    // AT_SYSINFO_EHDR (see initial_aux_vector). Like the signal trampoline it is
    // required: a failure aborts exec rather than leaving a dangling auxv entry.
    if super::vdso::has_builtin() {
        super::vdso::map_builtin(uspace)?;
    }

    map_elf(uspace, executable_bias, &prepared.executable, view)?;
    if let (Some(interpreter), Some(interpreter_bias)) = (
        prepared.interpreter.as_ref(),
        prepared.layout.interpreter_bias(),
    ) {
        map_elf(uspace, interpreter_bias, interpreter, view)?;
    }

    Ok(())
}

fn exec_entry(
    executable: &PreparedElfImage,
    interpreter: Option<&PreparedElfImage>,
    layout: &ExecLayoutPlan,
) -> KResult<VirtAddr> {
    let executable_bias = layout.executable_bias();
    let entry = if let (Some(interpreter), Some(interpreter_bias)) =
        (interpreter, layout.interpreter_bias())
    {
        interpreter.image.entry(interpreter_bias)?
    } else {
        executable.image.entry(executable_bias)?
    };
    Ok(VirtAddr::from_usize(entry))
}

fn initial_aux_vector(
    image: &ValidatedElfImage,
    layout: &ExecLayoutPlan,
    cred: &Cred,
    exec_ids: Option<ExecIds>,
    secure_exec: bool,
) -> KResult<Vec<AuxEntry>> {
    let executable_bias = layout.executable_bias();
    let mut auxv = vec![
        AuxEntry::new(
            AuxType::PHDR,
            image.program_header_address(executable_bias)?,
        ),
        AuxEntry::new(AuxType::PHENT, image.program_header_entry_size()),
        AuxEntry::new(AuxType::PHNUM, image.program_header_count()),
        AuxEntry::new(AuxType::PAGESZ, PAGE_SIZE_4K),
        AuxEntry::new(AuxType::CLKTCK, posix_types::USER_HZ as usize),
        AuxEntry::new(AuxType::ENTRY, image.entry(executable_bias)?),
        // Linux publishes the CPU capability word here, and user runtimes read
        // it instead of probing control registers: glibc's IFUNC resolvers and
        // LLVM's `getHostCPUFeatures` (behind llvmpipe's JIT) pick instruction
        // paths from it. Omitting it makes every reader see "no optional
        // features", and a JIT that still emits a feature-gated path faults.
        AuxEntry::new(AuxType::HWCAP, khal::cpu_hwcap()),
        // Linux `create_elf_tables()` also publishes the secondary mask and
        // the `times(2)` clock tick rate. Advertise a baseline HWCAP2 until
        // the architecture HAL exposes a separate bitmap.
        AuxEntry::new(AuxType::HWCAP2, 0),
        // Minimum signal-stack size. glibc/bionic size their alternate signal
        // stack from this; publishing a value smaller than the real signal
        // frame would overflow the stack during delivery. This is a
        // conservative upper bound covering the FP/SIMD signal frame on the
        // supported 64-bit architectures (Linux computes it from the exact
        // frame layout; a larger value only wastes a little altstack).
        AuxEntry::new(AuxType::MINSIGSTKSZ, MIN_SIGNAL_STACK_SIZE),
    ];
    // The built-in vDSO is mapped at this fixed address by map_prepared_image.
    // Publishing it here (before installation) is safe because the address is
    // fixed and the mapping is required, so the two cannot disagree.
    if super::vdso::has_builtin() {
        auxv.push(AuxEntry::new(
            AuxType::SYSINFO_EHDR,
            super::vdso::builtin_vaddr(),
        ));
    }
    if let Some(interpreter_bias) = layout.interpreter_bias() {
        auxv.push(AuxEntry::new(AuxType::BASE, interpreter_bias));
    }
    auxv.extend(identity_aux_entries(cred, exec_ids, secure_exec));
    Ok(auxv)
}

/// Samples the final image's set-ID bits, file capabilities and mount flags.
///
/// A `nosuid` mount suppresses both elevations. `no_new_privs` (`ids_allowed`
/// false) only declines the set-ID identity change, as Linux `bprm_fill_uid()`
/// does; `cap_bprm_creds_from_file()` still reads the file capability set and
/// relies on the downgrade clamp to prevent growth, which is also what clears
/// ambient for a capability-bearing image.
///
/// The attribute is read through the inode layer without the caller-facing
/// namespace policy: an exec that holds no capability must still see what the
/// file grants. A malformed attribute fails the exec with `EINVAL`, matching
/// `get_vfs_caps_from_disk()`, while an absent attribute, one owned by a
/// foreign user namespace, or a filesystem without extended attributes simply
/// carries no capabilities.
///
/// The caller samples the *resolved* image, so a script contributes its
/// interpreter's bits and never its own (Linux ignores set-ID bits on scripts).
fn sample_exec_security(location: &Path, cred: &Cred, ids_allowed: bool) -> KResult<ExecSecurity> {
    if location.mount().flags().contains(MountFlags::NOSUID) {
        return Ok(ExecSecurity::NONE);
    }
    // Sample mode, owner and the capability attribute under the same per-inode
    // serialization a concurrent revoke/`setxattr` takes, so the executed
    // image's security metadata cannot mix two generations.
    let inode = location.inode();
    let _inode_guard = inode.lock_inode_shared();
    let metadata = location.metadata();
    if metadata.mode.node_type() != NodeType::RegularFile {
        return Ok(ExecSecurity::NONE);
    }
    let permission = metadata.mode.permission();
    let set_uid = ids_allowed && permission.contains(NodePermission::SET_UID);
    // Set-GID only elevates an executable whose group-execute bit is set;
    // without it the bit is Linux's mandatory-locking mark.
    let set_gid = ids_allowed
        && permission.contains(NodePermission::SET_GID)
        && permission.contains(NodePermission::GROUP_EXEC);
    let ids = (set_uid || set_gid).then_some(ExecIds {
        euid: if set_uid { metadata.uid } else { cred.euid() },
        egid: if set_gid { metadata.gid } else { cred.egid() },
    });
    if !location.inode().has_extended_attributes() {
        return Ok(ExecSecurity {
            ids,
            file_caps: None,
        });
    }
    let file_caps = match XattrName::new(SECURITY_CAPABILITY_XATTR.as_bytes().to_vec()) {
        Ok(name) => match location.get_xattr_unchecked(&name) {
            // A version 3 attribute owned by a foreign user namespace does
            // not apply to this kernel's only namespace; Linux treats it as
            // absent. A malformed attribute is still `EINVAL`.
            Ok(value) => match FileCapabilities::parse(&value) {
                Ok(caps) => Some(caps),
                Err(KError::OperationNotPermitted) => None,
                Err(error) => return Err(error),
            },
            Err(error)
                if error == VfsError::from(LinuxError::ENODATA)
                    || error == VfsError::OperationNotSupported =>
            {
                None
            }
            Err(error) => return Err(error),
        },
        Err(_) => None,
    };
    Ok(ExecSecurity { ids, file_caps })
}

fn identity_aux_entries(
    cred: &Cred,
    exec_ids: Option<ExecIds>,
    secure_exec: bool,
) -> [AuxEntry; 5] {
    // A set-ID exec replaces the effective IDs, so the vector must publish the
    // post-exec identity. `secure_exec` also covers elevation an UID mismatch
    // cannot express, such as a file capability set with the effective flag.
    let euid = exec_ids.map_or_else(|| cred.euid(), |ids| ids.euid);
    let egid = exec_ids.map_or_else(|| cred.egid(), |ids| ids.egid);
    let is_secure = secure_exec || cred.ruid() != euid || cred.rgid() != egid;
    [
        AuxEntry::new(AuxType::UID, cred.ruid() as usize),
        AuxEntry::new(AuxType::EUID, euid as usize),
        AuxEntry::new(AuxType::GID, cred.rgid() as usize),
        AuxEntry::new(AuxType::EGID, egid as usize),
        AuxEntry::new(AuxType::SECURE, usize::from(is_secure)),
    ]
}

static_lock! {
    static ELF_LOADER: Mutex<ElfLoader> = Mutex::new(ElfLoader::new());
}

/// Clear the ELF cache.
///
/// Useful for removing noise during memory leak detection.
pub fn clear_elf_cache() {
    ELF_LOADER.lock().0.flush();
    #[cfg(feature = "tee_ta_sign")]
    tee_task_iface::tasign::clear_ta_head_cache();
}

fn script_interpreter_args(
    line: &str,
    script_path: &str,
    original_args: &[String],
) -> KResult<Vec<String>> {
    let args = line
        .trim()
        .splitn(2, |c: char| c.is_ascii_whitespace())
        .map(|s| s.trim_ascii().to_owned())
        .chain(iter::once(script_path.to_owned()))
        .chain(original_args.iter().skip(1).cloned())
        .collect::<Vec<_>>();
    if args.first().is_none_or(String::is_empty) {
        return Err(KError::InvalidInput);
    }
    Ok(args)
}

pub(super) fn prepare_initial_stack(
    args: &[String],
    envs: &[String],
    auxv: &[AuxEntry],
    execfn: &str,
) -> KResult<(VirtAddr, Vec<u8>, Vec<u8>)> {
    let ustack_top = VirtAddr::from_usize(kaddr_layout::USER_STACK_TOP);
    let ustack_size = kaddr_layout::USER_STACK_SIZE;
    let mut random_bytes = [0_u8; 16];
    entropy::fill_random(&mut random_bytes);
    let (stack_data, auxv_bytes) =
        app_stack_region_with_auxv(args, envs, auxv, ustack_top.into(), &random_bytes, execfn)
            .map_err(|_| KError::ArgumentListTooLong)?;
    if stack_data.len() > ustack_size {
        return Err(KError::ArgumentListTooLong);
    }
    let user_sp = ustack_top - stack_data.len();

    Ok((user_sp, stack_data, auxv_bytes))
}

/// Resolves and validates an executable, including its complete initial stack.
///
/// Requires sleepable task context and initialized filesystem/entropy services.
/// Kernel callers use the initial filesystem context; no current user MM is
/// required or modified. The result owns its pinned files and encoded argv/env.
///
/// # Errors
///
/// Propagates VFS, signature, ELF/layout and interpreter errors. Script recursion
/// is bounded; oversized stacks return `ArgumentListTooLong`. No target is modified.
pub fn prepare_user_app_request(request: ExecRequest) -> KResult<PreparedExecImage> {
    let mut script_depth = 0;
    let mut request = request;
    let mut original_execfn = None;
    loop {
        let binprm = request.prepare()?;
        match ElfLoader::prepare_binprm(binprm, original_execfn.as_deref())? {
            Ok(prepared) => return Ok(prepared),
            Err((binprm, data)) => {
                if !data.starts_with(b"#!") {
                    return Err(KError::InvalidExecutable);
                }
                if script_depth >= SCRIPT_RECURSION_MAX {
                    return Err(KError::FilesystemLoop);
                }
                let head = &data[2..data.len().min(256)];
                let pos = head
                    .iter()
                    .position(|byte| *byte == b'\n')
                    .unwrap_or(head.len());
                let line = core::str::from_utf8(&head[..pos]).map_err(|_| KError::InvalidInput)?;

                original_execfn.get_or_insert_with(|| binprm.display_path().to_owned());
                let new_args = script_interpreter_args(line, binprm.display_path(), binprm.args())?;
                let interpreter = new_args.first().ok_or(KError::InvalidInput)?.clone();
                request = ExecRequest::from_path(
                    interpreter,
                    new_args,
                    binprm.envs().to_vec(),
                    binprm.cred().clone(),
                )
                .with_ids_allowed(binprm.ids_allowed());
                script_depth += 1;
            }
        }
    }
}

/// Installs a prepared image into an exclusively borrowed, user-empty MM.
///
/// - `uspace`: target address space; must have no user VMAs yet.
/// - `prepared`: the prepared executable and interpreter image.
/// - `view`: when `Some`, registers each file-backed segment for cache
///   invalidation using the supplied live handle.
///
/// May allocate and block in sleepable task context. The caller supplies valid
/// kernel mappings; this function neither clears old mappings nor switches MM,
/// publishes a process, or selects fatal-error policy. No current user is needed.
///
/// # Returns
///
/// The entry point and initial user stack pointer, in that order.
///
/// # Errors
///
/// Returns `InvalidInput` without mapping if user VMAs already exist. Mapping,
/// population and write errors can leave a partially installed image; the caller
/// must discard it or apply its post-commit failure policy, not resume old code.
pub fn load_prepared_user_app(
    uspace: &mut MmSpace,
    prepared: PreparedExecImage,
    view: Option<PrivateFileViewSpec<'_>>,
) -> KResult<(VirtAddr, VirtAddr)> {
    if uspace.vmas().next().is_some() {
        return Err(KError::InvalidInput);
    }
    map_prepared_image(uspace, &prepared, view.as_ref())?;
    #[cfg(unittest)]
    if let Some(probe) = &prepared.partial_probe {
        assert!(uspace.find_vma(prepared.entry).is_some_and(|vma| {
            vma.flags()
                .contains(MappingFlags::USER | MappingFlags::EXECUTE)
        }));
        assert!(uspace.find_vma(prepared.user_sp).is_none());
        assert!(
            uspace
                .find_vma(kaddr_layout::USER_HEAP_BASE.into())
                .is_none()
        );
        probe
            .hits
            .fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        (probe.observe)(uspace);
        return Err(KError::NoMemory);
    }
    map_initial_stack_and_heap(uspace, prepared.user_sp, &prepared.stack_data)?;
    Ok((prepared.entry, prepared.user_sp))
}

/// Maps and populates the initial user stack and anonymous heap.
///
/// `user_sp` is the exact stack pointer inside the stack mapping and
/// `stack_data` is the encoded initial frame written at that address. The
/// caller must have installed the executable image first and still owns
/// commitment and failure policy; a failure can leave partial mappings.
pub(super) fn map_initial_stack_and_heap(
    uspace: &mut MmSpace,
    user_sp: VirtAddr,
    stack_data: &[u8],
) -> KResult<()> {
    let ustack_top = VirtAddr::from_usize(kaddr_layout::USER_STACK_TOP);
    let ustack_start = ustack_top - kaddr_layout::USER_STACK_SIZE;

    debug!("Mapping user stack: {ustack_start:#x?} -> {ustack_top:#x?}");

    // Linux places the main stack at the very top of the user address space
    // (STACK_TOP = TASK_SIZE - page gap) with nothing mapped above it. Match
    // that exactly: the stack VMA ends at USER_STACK_TOP and bionic derives the
    // main-thread stack top from that end. No extension/guard above the top —
    // any mapped VMA above STACK_TOP raises the end bionic probes and causes a
    // non-temporal memset overshoot fault.
    uspace.map(
        ustack_start,
        kaddr_layout::USER_STACK_SIZE,
        MappingFlags::READ | MappingFlags::WRITE | MappingFlags::USER,
        false,
        VmRuntimeRef::new_anon_private(ustack_start, PageSize::Size4K),
    )?;

    let user_sp_aligned = user_sp.align_down_4k();
    uspace.populate_area(
        user_sp_aligned,
        (ustack_top - user_sp_aligned).align_up_4k(),
        MappingFlags::READ | MappingFlags::WRITE,
    )?;
    uspace.write(user_sp, stack_data)?;

    let heap_start = VirtAddr::from_usize(kaddr_layout::USER_HEAP_BASE);
    let heap_size = kaddr_layout::USER_HEAP_SIZE;
    uspace.map(
        heap_start,
        heap_size,
        MappingFlags::READ | MappingFlags::WRITE | MappingFlags::USER,
        true,
        VmRuntimeRef::new_anon_private(heap_start, PageSize::Size4K),
    )?;

    Ok(())
}

unittest::path_mod_test!(tests, "../ut-tests/loader.rs");
