// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

use kernel_elf_parser::{AuxType, ElfError, ElfHeadersBuilder, ElfParser};

#[test]
fn test_elf_parser() {
    // A simple elf file compiled by the x86_64-linux-musl-gcc.
    // The parser borrows aligned ELF structures; padding the length alone
    // does not establish pointer alignment.
    #[repr(align(16))]
    struct AlignedElf([u8; include_bytes!("elf_static").len()]);
    let aligned_image = AlignedElf(*include_bytes!("elf_static"));
    let aligned_elf_bytes = aligned_image.0.as_slice();

    let builder = ElfHeadersBuilder::new(aligned_elf_bytes).expect("Failed to parse ELF header");
    let range = builder.ph_range().expect("Invalid program-header range");
    let headers = builder
        .build(&aligned_elf_bytes[range.start as usize..range.end as usize])
        .expect("Failed to parse program headers");

    let interp_base = 0x1000;
    let elf_parser = kernel_elf_parser::ElfParser::new(&headers, interp_base).unwrap();
    let base_addr = elf_parser.base();
    assert_eq!(base_addr, 0);

    let segments: Vec<_> = elf_parser
        .headers()
        .ph
        .iter()
        .filter(|ph| ph.get_type() == Ok(xmas_elf::program::Type::Load))
        .collect();
    assert_eq!(segments.len(), 4);
    let mut last_start = 0;
    for segment in segments.iter() {
        // start vaddr should be sorted
        assert!(segment.virtual_addr > last_start);
        last_start = segment.virtual_addr;
    }
    assert_eq!(segments[0].virtual_addr, 0x400000);

    test_ustack(&elf_parser);
}

fn test_ustack(elf_parser: &ElfParser) {
    let auxv = elf_parser.aux_vector(0x1000, None).collect::<Vec<_>>();
    // let phent = auxv.get(&AT_PHENT).unwrap();
    // assert_eq!(*phent, 56);
    auxv.iter().for_each(|entry| {
        if entry.get_type() == kernel_elf_parser::AuxType::PHENT {
            assert_eq!(entry.value(), 56);
        }
    });

    let args: Vec<String> = vec!["arg1".to_string(), "arg2".to_string(), "arg3".to_string()];
    let envs: Vec<String> = vec!["LOG=file".to_string()];

    // The highest address of the user stack.
    let ustack_end = 0x4000_0000;

    let random_bytes = [0x5a; 16];
    let stack_data = kernel_elf_parser::app_stack_region(
        &args,
        &envs,
        &auxv,
        ustack_end,
        &random_bytes,
        "/bin/test",
    )
    .unwrap();
    // The first 8 bytes of the stack is the number of arguments.
    assert_eq!(stack_data[0..8], [3, 0, 0, 0, 0, 0, 0, 0]);
}

#[test]
fn initial_stack_supports_empty_argv_and_terminates_auxv_last() {
    let stack_top = 0x4000_0000;
    let random_bytes = [0x5a; 16];
    let terminated_auxv = [kernel_elf_parser::AuxEntry::new(AuxType::NULL, 0)];
    let stack_data = kernel_elf_parser::app_stack_region(
        &[],
        &[],
        &terminated_auxv,
        stack_top,
        &random_bytes,
        "/bin/empty-argv",
    )
    .unwrap();
    let stack_base = stack_top - stack_data.len();

    let read_word = |word_index: usize| {
        let start = word_index * size_of::<usize>();
        usize::from_ne_bytes(
            stack_data[start..start + size_of::<usize>()]
                .try_into()
                .unwrap(),
        )
    };

    assert_eq!(read_word(0), 0);
    assert_eq!(read_word(1), 0);
    assert_eq!(read_word(2), 0);

    let mut aux_word = 3;
    let mut random_address = None;
    let mut execfn_address = None;
    loop {
        let kind = read_word(aux_word);
        let value = read_word(aux_word + 1);
        aux_word += 2;
        if kind == AuxType::NULL as usize {
            break;
        }
        if kind == AuxType::RANDOM as usize {
            random_address = Some(value);
        }
        if kind == AuxType::EXECFN as usize {
            execfn_address = Some(value);
        }
    }

    let random_offset = random_address.unwrap() - stack_base;
    assert_eq!(
        &stack_data[random_offset..random_offset + random_bytes.len()],
        &random_bytes
    );
    let execfn_offset = execfn_address.unwrap() - stack_base;
    assert_eq!(
        &stack_data[execfn_offset..execfn_offset + b"/bin/empty-argv\0".len()],
        b"/bin/empty-argv\0"
    );
}

#[test]
fn parser_rejects_missing_or_overflowing_program_header_addresses() {
    #[repr(align(8))]
    struct AlignedElf([u8; include_bytes!("elf_static").len()]);
    let image = AlignedElf(*include_bytes!("elf_static"));
    let builder = ElfHeadersBuilder::new(&image.0).unwrap();
    let range = builder.ph_range().unwrap();
    let mut headers = builder
        .build(&image.0[range.start as usize..range.end as usize])
        .unwrap();
    assert!(ElfParser::new(&headers, 0).is_ok());
    let ph_offset = headers.header.pt2.ph_offset();
    let header = headers
        .ph
        .iter_mut()
        .find(|header| header.offset <= ph_offset && ph_offset - header.offset < header.file_size)
        .unwrap();
    header.offset = 0;
    header.virtual_addr = u64::MAX;
    assert!(matches!(
        ElfParser::new(&headers, 0),
        Err(ElfError::ProgramHeaderAddressOverflow)
    ));
    headers.ph.clear();
    assert!(matches!(
        ElfParser::new(&headers, 0),
        Err(ElfError::ProgramHeaderTableUnmapped)
    ));
}

#[test]
fn argv_strings_lay_out_in_increasing_address_order() {
    // app_process64 `computeArgBlockSize` derives the argv block size as
    // `end(argv[argc-1]) - argv[0]` and feeds it to memset in
    // AndroidRuntime::setArgv0. That subtraction only stays positive when the
    // argv strings occupy increasing addresses (argv[0] lowest). A reversed
    // layout underflows the size and crashes zygote with a non-temporal memset
    // overshoot past the stack top.
    let stack_top = 0x4000_0000usize;
    let random_bytes = [0x5a; 16];
    let args: Vec<String> = vec![
        "zygote".to_string(),
        "--start-system-server".to_string(),
        "--abi-list=x86_64,arm64-v8a".to_string(),
    ];
    let envs: Vec<String> = vec!["ANDROID_ROOT=/system".to_string(), "PATH=/sbin".to_string()];
    let auxv = [kernel_elf_parser::AuxEntry::new(AuxType::NULL, 0)];
    let stack_data = kernel_elf_parser::app_stack_region(
        &args,
        &envs,
        &auxv,
        stack_top,
        &random_bytes,
        "/system/bin/app_process64",
    )
    .unwrap();
    let stack_base = stack_top - stack_data.len();

    let read_word = |word_index: usize| {
        let start = word_index * size_of::<usize>();
        usize::from_ne_bytes(
            stack_data[start..start + size_of::<usize>()]
                .try_into()
                .unwrap(),
        )
    };
    let read_cstr = |addr: usize| {
        let off = addr - stack_base;
        let end = stack_data[off..].iter().position(|&b| b == 0).unwrap() + off;
        String::from_utf8(stack_data[off..end].to_vec()).unwrap()
    };

    let argc = read_word(0);
    assert_eq!(argc, args.len());
    let argv_ptrs: Vec<usize> = (1..=argc).map(read_word).collect();
    for (i, ptr) in argv_ptrs.iter().enumerate() {
        assert_eq!(read_cstr(*ptr), args[i]);
    }
    // Strictly increasing string addresses, contiguous argv block.
    for pair in argv_ptrs.windows(2) {
        assert!(pair[0] < pair[1], "argv strings must increase in address");
    }
    let last = *argv_ptrs.last().unwrap();
    let block_size = (last + args.last().unwrap().len() + 1) as isize - argv_ptrs[0] as isize;
    assert!(block_size > 0, "computeArgBlockSize must not underflow");
    assert_eq!(
        block_size as usize,
        last + args.last().unwrap().len() + 1 - argv_ptrs[0]
    );

    // Environment strings also increase and sit above the argv block.
    let envp_start = argc + 2; // argv NULL terminator word
    let mut env_ptrs = Vec::new();
    let mut w = envp_start;
    loop {
        let p = read_word(w);
        if p == 0 {
            break;
        }
        env_ptrs.push(p);
        w += 1;
    }
    assert_eq!(env_ptrs.len(), envs.len());
    for (i, ptr) in env_ptrs.iter().enumerate() {
        assert_eq!(read_cstr(*ptr), envs[i]);
    }
    for pair in env_ptrs.windows(2) {
        assert!(pair[0] < pair[1], "env strings must increase in address");
    }
    assert!(
        *env_ptrs.first().unwrap() > last,
        "env sits above argv block"
    );
}
