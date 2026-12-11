#!/usr/bin/env groovy

import groovy.transform.Field

@Field Map ciResults = [:]
@Field Map teeResults = [:]
@Field List ciMetaIssues = []

pipeline {
    // 与 daily 一致：顶层不绑 agent；Prepare 走浮动池，各 arch 在 native 节点 Build+Run。
    agent none

    options {
        skipDefaultCheckout(true)
        timestamps()
        parallelsAlwaysFailFast()
        timeout(time: 90, unit: 'MINUTES')
        buildDiscarder(logRotator(numToKeepStr: '60', artifactNumToKeepStr: '60'))
    }

    parameters {
        string(name: 'PROJECT_REPO', defaultValue: 'https://gitee.com/openkylin/x-kernel')
        string(name: 'DEFAULT_BRANCH', defaultValue: 'main')
        string(name: 'LIBUTEE_REPO', defaultValue: 'https://gitee.com/openkylin/rust-libutee')
        string(name: 'TEST_HARNESS_REPO', defaultValue: 'https://gitee.com/openkylin/starry-test-harness')
        string(name: 'TEST_HARNESS_BRANCH', defaultValue: 'master')
        string(name: 'CI_BUILDER_IMAGE', defaultValue: 'yeanwang/x-kernel-builder:v3.2', description: 'Builder image; set a candidate tag for pre-release validation')
        string(name: 'ROOTFS_RELEASE_TAG', defaultValue: 'rootfs-v20261120', description: 'RootFS release; set a candidate tag for pre-release validation')
        booleanParam(name: 'ENABLE_DOC_CHECK', defaultValue: false, description: 'Run Rust documentation generation check')
        booleanParam(
            name: 'ENABLE_COVERAGE',
            defaultValue: false,
            description: 'Instrument unit tests and archive coverage HTML/info (enable for release/acceptance gates)'
        )
    }

    environment {
        CI = 'true'
        PROJECT_REPO = "${params.PROJECT_REPO}"
        DEFAULT_BRANCH = "${params.DEFAULT_BRANCH}"
        LIBUTEE_REPO = "${params.LIBUTEE_REPO}"
        TEST_HARNESS_REPO = "${params.TEST_HARNESS_REPO}"
        TEST_HARNESS_BRANCH = "${params.TEST_HARNESS_BRANCH}"
        AUX_RUST_TOOLCHAIN = 'nightly-2026-03-08'
        CARGO_TERM_COLOR = 'always'
        CARGO_TERM_QUIET = 'true'
        CARGO_HTTP_TIMEOUT = '120'
        CARGO_NET_RETRY = '3'
        CARGO_NET_GIT_FETCH_WITH_CLI = 'true'
        RUSTUP_DIST_SERVER = 'https://rsproxy.cn'
        RUSTUP_UPDATE_ROOT = 'https://rsproxy.cn/rustup'
        PYTHONUNBUFFERED = '1'
        ROOTFS_CACHE_DIR = '/xkernel-cache/rootfs'
        ROOTFS_VARIANT = 'xkernel-glibc'
        ROOTFS_RELEASE_TAG = "${params.ROOTFS_RELEASE_TAG?.trim() ?: 'rootfs-v20261120'}"
        HARNESS_JOBS = '2'
    }

    stages {
        // Query draft before Prepare: no builder image, checkout, or Check Runs yet.
        // A short Jenkins Build still exists; skipping Build entirely needs trigger-side filter.
        // No stage-level when: Replay builds restore giteePullRequestIid inside the stage first.
        stage('Gate: Draft PR') {
            steps {
                script {
                    // restoreReplayGiteeEnv only touches currentBuild; no agent needed.
                    restoreReplayGiteeEnv()
                    if (!env.giteePullRequestIid?.trim()) {
                        echo 'No PR context after replay restore; skip draft gate (manual / non-PR build)'
                        return
                    }
                    node(floatingGuestAgentLabel()) {
                        try {
                            if (queryGiteePullRequestIsDraft()) {
                                env.CI_DRAFT_SKIPPED = 'true'
                                // NOT_BUILT: not a green "CI passed"; no new PR comment
                                // (see finalizeDraftSkippedCiBuild — clears stale prior CI comments).
                                currentBuild.result = 'NOT_BUILT'
                                def tip = draftSkipHeadShaShort()
                                currentBuild.description = tip
                                    ? "PR#${env.giteePullRequestIid} 草稿，跳过 ${tip}"
                                    : "PR#${env.giteePullRequestIid} 草稿，跳过"
                                echo "PR#${env.giteePullRequestIid} is draft; skipping Prepare and Arch CI matrix (no new PR comment)"
                            } else {
                                echo "PR#${env.giteePullRequestIid} is not draft; continuing CI"
                            }
                        } finally {
                            cleanCiNodeWorkspace()
                        }
                    }
                }
            }
        }

        stage('Prepare') {
            when {
                expression { return !isDraftPrSkipped() }
            }
            steps {
                script {
                    withFloatingCiDocker('prepare') {
                        // Replay builds lose Gitee webhook env; restore before checkout/description.
                        restoreReplayGiteeEnv()
                        currentBuild.description = env.giteePullRequestIid?.trim()
                            ? "PR#${env.giteePullRequestIid}"
                            : "${env.DEFAULT_BRANCH} (manual)"
                        runPrepareStages()
                    }
                }
            }
        }

        stage('Arch CI matrix') {
            when {
                expression { return !isDraftPrSkipped() }
            }
            steps {
                script {
                    def archBranches = ciArchLegBranches()
                    echo "Arch CI branches: ${archBranches.keySet().findAll { it != 'failFast' }}"
                    parallel archBranches
                }
            }
        }

    }

    post {
        always {
            script {
                // post { always } still runs after FlowInterruptedException. An abort
                // during the draft query must not fall through into the non-draft
                // finalize (builder image, comment deletion, test reset).
                if (env.CI_TERMINATED == 'true') {
                    echo 'Build aborted or sandbox-rejected; skip draft cleanup and CI finalize'
                    return
                }
                if (isDraftPrSkipped()) {
                    // Quiet: no new comment / Check Runs. Still clears stale prior CI conclusions.
                    finalizeDraftSkippedCiBuild()
                } else {
                    withFloatingCiDocker('post') {
                        initializeCiWorkspace()
                        restoreCiPostMetaFromStash()
                        restoreStashedArchCiOutputs()
                        finalizeCiBuild()
                    }
                }
            }
        }
    }
}

// ==========================================================================
// Section 1: configuration and naming - stage names, arch matrix, switches, image, agent labels
// ==========================================================================

def sourceStageName() { return 'Source: Checkout & PR Base' }

def setupStageName() { return 'Setup: Rustfmt toolchain' }

def rustfmtStageName() { return 'Check: Rustfmt' }

def prepareSourceStashStageName() { return 'Prepare: Source snapshot stash' }

def preparePostMetaStashStageName() { return 'Prepare: Post meta stash' }

def runtimeTestArchitectures() { return ['x86_64', 'aarch64', 'riscv64'] }

/** Arch CI matrix legs: native x86_64/aarch64 + riscv64 on the floating agent pool. */
def ciMatrixArchitectures() { return runtimeTestArchitectures() }

def teeTestArchitectures() { return ['x86_64', 'aarch64'] }

def teeTestBinaries() { return ['storage_test', 'cryp_test'] }

def docCheckEnabled() { return params.ENABLE_DOC_CHECK?.toString()?.toBoolean() ?: false }

def coverageEnabled() { return params.ENABLE_COVERAGE?.toString()?.toBoolean() ?: false }

/** Propagate into xconfig/xkmake: 0 skips instrument-coverage and host report generation. */
def coverageEnableEnv() {
    return "XKERNEL_ENABLE_COVERAGE=${coverageEnabled() ? '1' : '0'}"
}

def ciSourceStashName() {
    return 'x-kernel-ci-source-snapshot'
}

def ciPostMetaStashName() {
    return 'x-kernel-ci-post-meta'
}

def ciArchOutputStashName(String arch) {
    return "x-kernel-ci-arch-output-${arch}"
}

def ciBuilderImage() {
    // Agents preload the platform image with docker load (tag preserved, digest may differ).
    return params.CI_BUILDER_IMAGE?.trim() ?: 'yeanwang/x-kernel-builder:v3.2'
}

// Fixed native hosts (same as daily-test); ops adds labels on these nodes in Jenkins.
def nativeGuestAgentLabels() {
    return [
        aarch64: 'xkernel-arm64-01',
        x86_64: 'xkernel-amd64-01',
    ]
}

def floatingGuestAgentLabel() {
    return 'xkernel-agent && docker && vhost-vsock && container-vsock'
}

def guestAgentLabelForArch(String arch) {
    def nativeLabels = nativeGuestAgentLabels()
    if (nativeLabels.containsKey(arch)) {
        return nativeLabels[arch]
    }
    if (arch == 'riscv64') {
        return floatingGuestAgentLabel()
    }
    error("No Jenkins agent label mapping for guest arch: ${arch}")
}

// ==========================================================================
// Section 2: workspace paths, target layout and platform mappings
// ==========================================================================

def rootWorkspace() {
    return env.ROOT_WS?.trim() ?: env.WORKSPACE
}

def ciRootDir() {
    return "${rootWorkspace()}/.ci"
}

def ciSourceDir() {
    return "${ciRootDir()}/source"
}

def ciWorkRoot() {
    return "${ciRootDir()}/work"
}

def ciStageLogRoot() {
    return "${ciRootDir()}/stage-logs"
}

def ciGiteeRoot() {
    return "${ciRootDir()}/gitee"
}

/** Container-local build output root: the /xkernel-target volume mount point. */
def ciTargetRoot() {
    return '/xkernel-target'
}

def targetDirForBuild(String platform) {
    return "${ciTargetRoot()}/build-${platform}"
}

def targetDirForDylint(String platform) {
    return "${ciTargetRoot()}/dylint-${platform}"
}

def targetDirForGuestCases(String arch) {
    return "${ciTargetRoot()}/guest-cases-${arch}-gnu-dynamic"
}

def targetDirForArch(String arch) {
    return "${ciTargetRoot()}/runtime-${arch}"
}

def targetDirForUnittest(String arch) {
    return "${ciTargetRoot()}/unittest-${arch}"
}

def targetDirForDoc(String arch) {
    return "${ciTargetRoot()}/doc-${arch}"
}

def ciArtifactRoot() {
    return "${ciTargetRoot()}/ci-artifacts"
}

def defconfigFor(String arch) {
    return "platforms/kplat-${arch}/qemu_defconfig"
}

def defconfigForPlatform(String platform) {
    return "platforms/${platform}/qemu_defconfig"
}

def archForPlatform(String platform) {
    if (platform.startsWith('kplat-')) {
        def kplatArch = platform.substring('kplat-'.length()).split('-')[0]
        if (kplatArch in ciMatrixArchitectures().collect { it.toString() }) {
            return kplatArch
        }
    }
    if (platform.startsWith('aarch64')) return 'aarch64'
    if (platform.startsWith('x86_64')) return 'x86_64'
    if (platform.startsWith('riscv64')) return 'riscv64'
    error("Unsupported platform: ${platform}")
}

def targetTripleFor(String archOrPlatform) {
    if (archOrPlatform.startsWith('aarch64')) return 'aarch64-unknown-none-softfloat'
    if (archOrPlatform.startsWith('x86')) return 'x86_64-unknown-none'
    if (archOrPlatform.startsWith('riscv64')) return 'riscv64gc-unknown-none-elf'
    error("Unsupported arch/platform: ${archOrPlatform}")
}

def artifactNameForNormal(String arch) {
    return "${arch}-normal"
}

def artifactNameForUnittest(String arch) {
    return "${arch}-unittest"
}

def sanitizeStageFileName(String stageName) {
    return stageName.replaceAll(/[^A-Za-z0-9._-]+/, '_').take(80)
}

// ==========================================================================
// Section 3: node and container lifecycle - preflight hygiene, builder container, workspace
// ==========================================================================

def withCiRootWs(String rootWs, Closure body) {
    def harnessRoot = "${rootWs}/.ci/rootfs-harness"
    // TARGET_DIR is a path inside the builder container, so it is injected here
    // (every body enters through this wrapper) rather than in the top-level env block.
    withEnv(["ROOT_WS=${rootWs}", "TARGET_DIR=${ciTargetRoot()}", "HARNESS_ROOTFS_DIR=${harnessRoot}",
             "ROOTFS_LATEST_FILE=${harnessRoot}/rootfs/releases/${env.ROOTFS_RELEASE_TAG}.json"]) {
        body.call()
    }
}

def cleanCiNodeWorkspace() {
    cleanWs deleteDirs: true, disableDeferredWipeout: true, notFailBuild: true
}

/**
 * Deterministic per-build target volume name: xkernel-target-<jobslug>-b<BUILD>-<scope>.
 * Named volumes keep the old anonymous-volume isolation (fresh per container, never
 * shared across builds) while staying enumerable, so node hygiene can reclaim them.
 */
def ciJobSlug() {
    def raw = env.JOB_NAME?.trim() ?: 'ci'
    def slug = raw.replaceAll('[^A-Za-z0-9_.-]', '-').replaceAll('^[^A-Za-z0-9]+', '')
    if (slug.length() > 60) {
        slug = slug.substring(0, 60)
    }
    slug = slug.replaceAll('[^A-Za-z0-9]+$', '')
    return slug ?: 'ci'
}

/**
 * Hygiene sweep prefix: every CI target volume, any job and any build, so
 * leftovers of hard-killed runs are reclaimed by the next preflight on the
 * host. Active volumes are protected by the container-reference check, not
 * by the name: a concurrent build's container exists from creation until
 * inside() teardown, which is exactly the window its volume is in use.
 */
def ciTargetVolumeScanPrefix() {
    return 'xkernel-target-'
}

def ciTargetVolumeName(String scope) {
    return "${ciTargetVolumeScanPrefix()}${ciJobSlug()}-b${env.BUILD_NUMBER}-${scope}"
}

def ciBuilderDockerArgs(String scope, String seccompProfile = 'unconfined') {
    // Docker Workflow tokenizes this argument string; quote the agent workspace path.
    def seccompOption = "seccomp=${seccompProfile}".replace('\\', '\\\\').replace('"', '\\"')
    return '--dns 223.5.5.5 ' +
        // Older hosts charge concurrent io_uring queues to the shared UID's memlock budget.
        '--ulimit memlock=67108864:67108864 ' +
        "--mount type=volume,src=${ciTargetVolumeName(scope)},dst=/xkernel-target " +
        '--mount type=volume,src=xkernel-cargo-home-v2,dst=/xkernel-cache/cargo ' +
        // Keep Rustup temporary files and toolchains on the same filesystem.
        '--mount type=volume,src=xkernel-rustup-home-v6,dst=/usr/local/rustup ' +
        '--mount type=volume,src=xkernel-rootfs-cache-v3,dst=/xkernel-cache/rootfs ' +
        '--device=/dev/kvm --device=/dev/vhost-vsock --group-add 36 ' +
        // Node hygiene only ever reaps docker objects carrying the x-kernel-ci label.
        "--label x-kernel-ci=true --label x-kernel-ci.job=${ciJobSlug()} " +
        "--label x-kernel-ci.build=${env.BUILD_NUMBER} --label x-kernel-ci.scope=${scope} " +
        "--security-opt \"${seccompOption}\" --security-opt no-new-privileges=true"
}

/** Worst-case headroom for concurrent CI containers (~20 GiB peak each) on one host. */
def ciNodeMinFreeGb() {
    return 100
}

/**
 * Host-side node hygiene, run before any builder container starts. It only ever
 * touches docker objects this CI owns: containers labeled `x-kernel-ci=true` and
 * volumes named `xkernel-target-*` (any job/build; reference check protects
 * active ones). Compile hosts are shared
 * with other teams, so `docker volume prune` and unscoped rm are forbidden.
 * Set `_CI_HYGIENE_DRY_RUN=1` in the agent environment to print actions instead of reaping.
 */
def ciNodeHygieneScript() {
    return '''#!/bin/bash
set -euo pipefail

dry_run="${_CI_HYGIENE_DRY_RUN:-0}"
label_key='x-kernel-ci'
volume_prefix="${CI_TARGET_VOLUME_PREFIX:?CI_TARGET_VOLUME_PREFIX is required}"
min_free_gb="${CI_NODE_MIN_FREE_GB:-100}"
scope="${CI_NODE_SCOPE:-unknown}"

run_cmd() {
    if [ "$dry_run" = '1' ]; then
        echo "[dry-run] would run: $*"
    else
        "$@" >/dev/null
    fi
}

echo "CI node hygiene on ${NODE_NAME:-$(hostname)} (scope=${scope} dry_run=${dry_run})"

# 1) Terminal CI containers left by killed or aborted runs (they pin target volumes).
for c in $(docker ps -aq --filter "label=${label_key}=true" --filter status=exited --filter status=dead); do
    echo "reaping exited CI container $(docker inspect --format '{{.Name}} {{.Config.Labels}}' "$c" 2>/dev/null || echo "$c")"
    run_cmd docker rm -f "$c" || true
done

# 2) CI containers still running long past the 90-minute pipeline timeout.
now_epoch="$(date +%s)"
for c in $(docker ps -q --filter "label=${label_key}=true" --filter status=running); do
    started_at="$(docker inspect --format '{{.State.StartedAt}}' "$c" 2>/dev/null || true)"
    if [ -z "$started_at" ] || [ "$started_at" = '0001-01-01T00:00:00Z' ]; then continue; fi
    started_epoch="$(date -d "$started_at" +%s 2>/dev/null || echo "$now_epoch")"
    if [ $(( now_epoch - started_epoch )) -gt 86400 ]; then
        echo "reaping stale running CI container $(docker inspect --format '{{.Name}}' "$c" 2>/dev/null || echo "$c")"
        run_cmd docker rm -f "$c" || true
    fi
done

# 3) CI target volumes no container references (any state protects them).
#    The sweep spans all jobs/builds so killed runs' leftovers are reclaimed;
#    concurrent builds stay safe because their containers exist while in use.
volume_names="$(docker volume ls -q | { grep -E "^${volume_prefix}" || true; })"
for v in $volume_names; do
    if [ -z "$(docker ps -aq --filter "volume=$v")" ]; then
        echo "reaping unreferenced CI volume $v"
        run_cmd docker volume rm "$v" || true
    fi
done

# 4) Capacity gate on the Docker data root (the filesystem that holds all volumes).
#    Reporting-only scopes (post) skip the gate: their container writes KB-scale
#    logs/manifests and must start even on a nearly-full disk, otherwise the
#    infrastructure failure would never be annotated on the PR.
docker_root="$(docker info --format '{{.DockerRootDir}}' 2>/dev/null || echo /var/lib/docker)"
avail_kb="$(df -Pk "$docker_root" | awk 'NR==2 {print $4}')"
required_kb=$(( min_free_gb * 1024 * 1024 ))
echo "docker root ${docker_root}: ${avail_kb} KiB free (gate ${required_kb} KiB)"
if [ "${CI_NODE_DISK_GATE:-1}" != '1' ]; then
    echo "disk gate skipped for reporting-only scope=${scope}"
elif [ "${avail_kb:-0}" -lt "$required_kb" ]; then
    echo "node preflight failed: less than ${min_free_gb} GiB free on ${docker_root}" >&2
    df -h "$docker_root" >&2 || true
    exit 1
fi
echo "CI node hygiene done"
'''
}

def ciNodePreflight(String scope, boolean diskGate = true) {
    def rc = -1
    withEnv([
        "CI_NODE_SCOPE=${scope}",
        "CI_TARGET_VOLUME_PREFIX=${ciTargetVolumeScanPrefix()}",
        "CI_NODE_MIN_FREE_GB=${ciNodeMinFreeGb()}",
        "CI_NODE_DISK_GATE=${diskGate ? '1' : '0'}",
    ]) {
        rc = sh(returnStatus: true, label: 'CI node preflight (orphan reclaim + disk gate)',
                script: ciNodeHygieneScript())
    }
    if (rc != 0) {
        def msg = "编译机节点预检失败(scope=${scope}, node=${env.NODE_NAME}, rc=${rc}):" +
            '宿主 docker 卫生脚本执行异常或磁盘可用空间低于阈值,属基础设施问题,与 PR 代码无关。' +
            '请稍后 rerun;持续失败请通知维护者检查编译机 /var/lib/docker 所在分区。'
        recordCiMetaIssue(msg)
        error(msg)
    }
}

/** inside() tears the container down without `docker rm -v`, so drop the named volume here. */
def reclaimCiTargetVolume(String scope) {
    sh(returnStatus: true, label: 'Reclaim CI target volume',
       script: "docker volume rm '${ciTargetVolumeName(scope)}' >/dev/null 2>&1 || true")
}

/**
 * Single owner of the CI node lifecycle: enter node → host-side preflight →
 * optional host prep → builder container on a named target volume → finally
 * volume reclaim + workspace cleanup. Every stage body runs inside this wrapper;
 * use withFloatingCiDocker / withArchCiAgent rather than calling it directly.
 */
def withCiBuilderNode(Map opts, Closure body) {
    node(opts.label) {
        try {
            ciNodePreflight(opts.scope, opts.diskGate != false)
            opts.hostPrep?.call()
            def rootWs = pwd()
            // The ARM builder's host kernel misreports io_uring polls on signalfd.
            // Select by node, since the floating riscv64 leg can also run there;
            // arch legs run hostPrep (unstash) first, so the profile file exists.
            def seccompProfile = 'unconfined'
            if (opts.archLeg && env.NODE_NAME == nativeGuestAgentLabels().aarch64) {
                seccompProfile = "${rootWs}/.ci/source/scripts/ci/no-io-uring-seccomp.json"
            }
            docker.image(ciBuilderImage()).inside(ciBuilderDockerArgs(opts.scope, seccompProfile)) {
                withCiRootWs(rootWs) {
                    body.call()
                }
            }
        } finally {
            reclaimCiTargetVolume(opts.scope)
            cleanCiNodeWorkspace()
        }
    }
}

def withFloatingCiDocker(String scope, Closure body) {
    // post only reports (KB-scale writes): keep its disk gate off so a full
    // disk still gets annotated on the PR instead of dying before finalize.
    withCiBuilderNode(label: floatingGuestAgentLabel(), scope: scope, archLeg: false,
                      diskGate: scope != 'post') {
        body.call()
    }
}

def withArchCiAgent(String arch, Closure body) {
    withCiBuilderNode(
        label: guestAgentLabelForArch(arch),
        scope: arch,
        archLeg: true,
        hostPrep: { prepareArchCiWorkspace(arch) }) {
        body.call()
    }
}

def prepareArchCiWorkspace(String arch) {
    deleteDir()
    unstash ciSourceStashName()
    sh label: 'Prepare per-arch CI workspace layout', script: '''#!/bin/bash
set -euo pipefail
install -d -m 0755 .ci/work .ci/gitee/manifests .ci/stage-logs
'''
    echo "Arch CI ${arch} on ${env.NODE_NAME}"
}

def initializeCiWorkspace() {
    // The declarative Docker agent has already bind-mounted WORKSPACE.
    // Deleting the mount point replaces its inode and makes later docker exec
    // calls fail. Remove only its contents so the bind mount remains valid.
    sh(
        label: 'Clean CI workspace contents',
        script: '''#!/bin/bash
set -euo pipefail

if [[ -z "${WORKSPACE:-}" || "${PWD}" != "${WORKSPACE}" ]]; then
    echo "Refusing to clean unexpected workspace: PWD=${PWD}, WORKSPACE=${WORKSPACE:-unset}" >&2
    exit 2
fi

find "${WORKSPACE}" -mindepth 1 -maxdepth 1 -exec rm -rf -- {} +
'''
    )
}

// ==========================================================================
// Section 4: stage catalog and runners - serial/parallel specs, failFast legs
// ==========================================================================

def ciSequentialStages() {
    return [
        [name: sourceStageName(), failure: '源码准备失败（可能是分支分叉需要 rebase）'],
        [name: setupStageName(), failure: 'rustfmt 工具链安装失败'],
        [name: rustfmtStageName(), failure: 'cargo fmt --check 发现格式问题'],
        [name: prepareSourceStashStageName(), failure: '源码快照 stash 失败，arch leg 无法 unstash'],
        [name: preparePostMetaStashStageName(), failure: 'Post 元数据 stash 失败，Gitee finalize 可能不可用'],
    ]
}

def ciBuildStages() {
    def stages = [[
        name: 'Build Check: aarch64-crosvm-virt',
        failure: 'clippy 或 build 失败',
        type: 'build',
        arch: 'aarch64',
        platform: 'aarch64-crosvm-virt',
        defconfig: 'platforms/kplat-aarch64/qemu_crosvm_defconfig',
    ], [
        name: 'Build Check: kplat-aarch64-virtcca',
        failure: 'clippy 或 build 失败',
        type: 'build',
        arch: 'aarch64',
        platform: 'kplat-aarch64-virtcca',
        defconfig: 'platforms/kplat-aarch64/qemu_virtcca_defconfig',
    ], [
        name: 'Lint Check: dylint kplat-aarch64',
        failure: 'dylint 发现违反 docs/code-guidelines 规则的代码',
        type: 'dylint',
        arch: 'aarch64',
        platform: 'kplat-aarch64',
        defconfig: 'platforms/kplat-aarch64/qemu_defconfig',
        lockStat: true,
    ], [
        name: 'Lint Check: dylint kplat-x86_64',
        failure: 'dylint 发现违反 docs/code-guidelines 规则的代码',
        type: 'dylint',
        arch: 'x86_64',
        platform: 'kplat-x86_64',
        defconfig: 'platforms/kplat-x86_64/qemu_defconfig',
    ]]

    if (docCheckEnabled()) {
        stages << [
            name: 'Doc Check: aarch64',
            failure: 'Rust 文档生成失败',
            type: 'doc',
            arch: 'aarch64',
        ]
    }

    ciMatrixArchitectures().each { arch ->
        stages << [
            name: "Build Artifact: kplat-${arch}",
            failure: 'clippy 或 normal build 失败',
            type: 'build_artifact',
            arch: arch,
        ]
        stages << [
            name: "Build Artifact: kplat-${arch} unittest",
            failure: 'unittest build 失败',
            type: 'unittest_build',
            arch: arch,
        ]
    }

    return stages
}

def ciRunStages() {
    def stages = []

    ciMatrixArchitectures().each { arch ->
        stages << [
            name: "Runtime Test: kplat-${arch}",
            failure: 'runtime 测试失败',
            type: 'runtime_run',
            arch: arch,
        ]
        stages << [
            name: "Unit Tests: kplat-${arch}",
            failure: '单元测试或覆盖率生成失败',
            type: 'unittest_run',
            arch: arch,
        ]
    }

    // Host `#[test]` suites run natively on the x86_64 leg (host == the agent).
    // Complements the in-guest `unittest_run`: it executes the workspace Cargo
    // lib/integration tests that no prior CI stage ever ran.
    stages << [
        name: 'Host Tests: x86_64',
        failure: '宿主单元测试失败',
        type: 'host_tests',
        arch: 'x86_64',
    ]

    teeTestArchitectures().each { arch ->
        stages << [
            name: "TEE Tests: ${arch}",
            failure: 'TEE 测试失败',
            type: 'tee_run',
            arch: arch,
        ]
    }

    return stages
}

def ciArchSetupStageName(String arch) {
    return "Setup: ${arch} toolchains"
}

def ciArchCollectStageName(String arch) {
    return "Collect: ${arch} outputs"
}

def ciArchSetupStages() {
    return ciMatrixArchitectures().collect { arch ->
        [
            name: ciArchSetupStageName(arch.toString()),
            failure: 'leg 节点工具链安装或 rootfs 缓存准备失败',
            type: 'arch_setup',
            arch: arch,
        ]
    }
}

def ciArchCollectStages() {
    return ciMatrixArchitectures().collect { arch ->
        [
            name: ciArchCollectStageName(arch.toString()),
            failure: '架构输出 stash 或制品归档失败',
            type: 'arch_collect',
            arch: arch,
        ]
    }
}

def ciParallelStages() {
    return ciArchSetupStages() + ciBuildStages() + ciRunStages() + ciArchCollectStages()
}

def ciStageNames(List stages) {
    return stages.collect { it.name }
}

def ciStageOrder() {
    return ciSequentialStageOrder() + ciParallelStageOrder()
}

/** 并行阶段顺序（PR 评论表格 + gitee_check_runs.py manifest） */
def ciParallelStageOrder() {
    return ciStageNames(ciParallelStages())
}

/** 串行阶段顺序（PR 评论表格 + gitee_check_runs.py manifest） */
def ciSequentialStageOrder() {
    return ciStageNames(ciSequentialStages())
}

def ciFailureDetail(String stageName) {
    def stage = (ciSequentialStages() + ciParallelStages()).find { it.name == stageName }
    return stage?.failure ?: "${stageName} 失败，请查看 Jenkins 日志"
}

/**
 * Prepare orchestration: checkout and gate stages first, then best-effort
 * stashes for the arch legs and Post. A stage failure never suppresses the
 * stashes; the first failure (stage or stash) is rethrown at the end.
 */
def runPrepareStages() {
    def prepareError = null
    def prepareSucceeded = false
    try {
        runCiStage(sourceStageName(), ciFailureDetail(sourceStageName()), false) {
            initializeCiWorkspace()
            prepareSource()
            // Create parallel Check Run placeholders first (earlier → lower on Gitee PR).
            giteeStartParallelCheckRuns()
            giteeStartCheckRun(sourceStageName())
        }
        runCiStage(setupStageName(), ciFailureDetail(setupStageName())) {
            checkBuildEnvironment()
        }
        runCiStage(rustfmtStageName(), ciFailureDetail(rustfmtStageName())) {
            runRustfmt()
        }
        prepareSucceeded = true
    } catch (e) {
        prepareError = e
    } finally {
        if (prepareSucceeded) {
            try {
                beginPrepareStashStage(prepareSourceStashStageName())
                stashCiSourceSnapshot()
                completePrepareStashOutcome(prepareSourceStashStageName())
            } catch (stashErr) {
                echo "Source snapshot stash failed: ${stashErr.message}"
                completePrepareStashOutcome(prepareSourceStashStageName(), stashErr)
                prepareError = prepareError ?: stashErr
            }
        }
        try {
            beginPrepareStashStage(preparePostMetaStashStageName())
            stashCiPostMeta()
            completePrepareStashOutcome(preparePostMetaStashStageName())
        } catch (stashErr) {
            echo "Post meta stash failed: ${stashErr.message}"
            completePrepareStashOutcome(preparePostMetaStashStageName(), stashErr)
            prepareError = prepareError ?: stashErr
        }
    }
    if (prepareError != null) {
        throw prepareError
    }
}

def runCiStage(String stageName, String failedDetail, Closure body) {
    runCiStage(stageName, failedDetail, true, body)
}

def runCiStage(String stageName, String failedDetail, boolean startCheckRun, Closure body) {
    if (startCheckRun) {
        giteeStartCheckRun(stageName)
    }

    try {
        body.call()
        ciResults[stageName] = [status: 'passed']
    } catch (e) {
        if (isCiAborted(e)) {
            ciResults[stageName] = [
                status: 'skipped',
                detail: '因其他并行阶段失败而中止（fail-fast）',
            ]
        } else {
            ciResults[stageName] = [status: 'failed', detail: buildFailureDetail(stageName, failedDetail, e)]
        }
        throw e
    } finally {
        ciFinishGiteeStage(stageName, ciResults, failedDetail)
    }
}

def isCiAborted(Throwable error) {
    def ex = error
    while (ex != null) {
        if (ex instanceof org.jenkinsci.plugins.workflow.steps.FlowInterruptedException) {
            return true
        }
        ex = ex.getCause()
    }
    return false
}

def isSandboxRejected(Throwable error) {
    def ex = error
    while (ex != null) {
        if (ex instanceof org.jenkinsci.plugins.scriptsecurity.sandbox.RejectedAccessException) {
            return true
        }
        ex = ex.getCause()
    }
    return false
}

/**
 * Abort, step timeout, and Script Security rejections must leave the step.
 * Only ordinary API / parse failures are retried or degraded by the caller.
 * Workspace release stays in the caller's finally.
 */
def propagateCiTermination(Throwable error) {
    if (error != null && (isCiAborted(error) || isSandboxRejected(error))) {
        // Visible to post { always }, which Jenkins still enters after an abort.
        env.CI_TERMINATED = 'true'
        throw error
    }
}

/** Single source of truth for draft skip (survives agent hops via env). */
def isDraftPrSkipped() {
    return env.CI_DRAFT_SKIPPED == 'true'
}

/**
 * Resolve whether the current Gitee PR is a draft.
 * Gitee GET /pulls/{number} returns boolean field `draft` (verified against openkylin/x-kernel).
 * Only explicit draft=true skips CI. Ordinary query / parse failures continue as non-draft and
 * record a meta issue — never silent-skip, never fail the whole pipeline on API jitter.
 * Abort and timeout (FlowInterruptedException) are not retries: Jenkins stops the run
 * only when that exception leaves this step. Script Security rejections propagate too.
 */
def queryGiteePullRequestIsDraft() {
    def prNumber = env.giteePullRequestIid?.trim()
    if (!prNumber) {
        return false
    }
    def namespace = env.giteeTargetNamespace ?: 'openkylin'
    def repo = env.giteeTargetRepoName ?: 'x-kernel'
    def raw = ''
    def lastErr = ''
    def attempts = [1, 2, 3]
    for (attempt in attempts) {
        try {
            withCredentials([string(credentialsId: 'gitee-token-secret', variable: 'GITEE_TOKEN')]) {
                raw = sh(
                    label: "Query Gitee PR draft status (attempt ${attempt}/3)",
                    script: """#!/bin/bash
set -uo pipefail
curl -sS -G --fail --max-time 20 \\
  'https://gitee.com/api/v5/repos/${namespace}/${repo}/pulls/${prNumber}' \\
  --data-urlencode "access_token=\${GITEE_TOKEN}"
""",
                    returnStdout: true
                ).trim()
            }
            if (raw) {
                break
            }
            lastErr = 'empty body'
        } catch (e) {
            propagateCiTermination(e)
            lastErr = e.message ?: e.toString()
            echo "Gitee draft query attempt ${attempt}/3 failed: ${lastErr}"
            raw = ''
        }
        if (attempt < 3 && !raw) {
            sleep time: attempt * 2, unit: 'SECONDS'
        }
    }
    if (!raw) {
        recordCiMetaIssue("Gitee draft query failed for PR#${prNumber}; continuing as non-draft (${lastErr})")
        return false
    }
    writeFile file: '.ci-draft-pr.json', text: raw
    def data
    try {
        data = readJSON file: '.ci-draft-pr.json'
    } catch (e) {
        propagateCiTermination(e)
        recordCiMetaIssue("Gitee draft query JSON parse failed for PR#${prNumber}; continuing as non-draft (${e.message})")
        return false
    }
    if (!(data instanceof Map) || !data.containsKey('draft')) {
        recordCiMetaIssue("Gitee PR API response missing draft field for PR#${prNumber}; continuing as non-draft")
        return false
    }
    // Accept boolean true or string "true" from API serialization.
    return data.draft == true || data.draft?.toString() == 'true'
}

/** Head SHA for draft-skip descriptions (env only — no agent / git). */
def draftSkipHeadShaShort() {
    def sha = (env.GIT_COMMIT ?: env.giteePullRequestLastCommit ?:
        env.giteeAfterCommitSha ?: env.sha ?: '').trim()
    return sha ? sha.take(8) : ''
}

/**
 * Draft skip: quiet exit. Do not post a new PR comment or mark SUCCESS
 * (that looked like CI passed). Still occupies a Jenkins Build number until
 * the trigger filters drafts.
 *
 * If this PR previously ran CI as non-draft, old <!-- x-kernel-ci --> comments
 * and Gitee test-pass status can linger and look like they cover the current tip.
 * When a re-check still reports draft, clear those without publishing a new conclusion.
 *
 * That re-check is not an ownership lock. After it returns true the PR can still
 * become ready, and a newer build can publish before deleteOldCiComments() and
 * giteeTestReset(). Nothing serializes those updates per PR, head, or build, so a
 * newer conclusion can still be removed. Further queries do not close that window.
 */
def finalizeDraftSkippedCiBuild() {
    restoreReplayGiteeEnv()
    def pr = env.giteePullRequestIid?.trim()
    def tip = draftSkipHeadShaShort()
    currentBuild.result = 'NOT_BUILT'
    if (pr) {
        currentBuild.description = tip ? "PR#${pr} 草稿，跳过 ${tip}" : "PR#${pr} 草稿，跳过"
    } else {
        currentBuild.description = tip ? "草稿，跳过 ${tip}" : '草稿，跳过'
    }
    echo "Draft PR${pr ? " #${pr}" : ''}: skipped CI (NOT_BUILT, no new Gitee comment / Check Run)"

    if (!pr) {
        return
    }
    // Brief agent lease: curl + Jenkins readJSON (same as Gate draft query; no
    // docker / host python3). Re-query before mutating PR side-effects.
    // false (including an ordinary query failure) leaves existing comments alone.
    // true does not reserve the PR: a newer build can still publish first.
    node(floatingGuestAgentLabel()) {
        try {
            if (!queryGiteePullRequestIsDraft()) {
                echo "PR#${pr} is no longer draft (or draft re-check failed) at finalize; skip stale-CI cleanup"
                return
            }
            deleteOldCiComments()
            giteeTestReset()
        } catch (e) {
            propagateCiTermination(e)
            echo "Draft-skip PR cleanup skipped: ${e.message}"
        } finally {
            cleanCiNodeWorkspace()
        }
    }
}

def buildFailureDetail(String stageName, String defaultDetail, Throwable error) {
    def details = []
    if (defaultDetail?.trim()) {
        details << defaultDetail.trim()
    }

    def message = error?.message?.trim()
    if (message && !details.any { message.contains(it) }) {
        details << "Jenkins 异常: ${message}"
    }

    return details ? details.join('\n') : "${stageName} 失败，请查看 Jenkins 日志"
}

def ciSpecArch(Map spec) {
    def explicit = spec.arch?.toString()?.trim()
    if (explicit) {
        return explicit
    }
    def platform = spec.platform?.toString()?.trim()
    if (platform) {
        return archForPlatform(platform)
    }
    return null
}

def ciBuildStagesForArch(String arch) {
    return ciBuildStages().findAll { spec ->
        ciSpecArch(spec) == arch
    }
}

def ciRunStagesForArch(String arch) {
    return ciRunStages().findAll { spec ->
        ciSpecArch(spec) == arch
    }
}

/** Per-arch parallel branches for one leg's stage specs (build or run). */
def ciParallelBranchesForStages(List stageSpecs) {
    def branches = [:]
    stageSpecs.each { stageSpec ->
        def spec = stageSpec
        branches[spec.name] = {
            runParallelCiStage(spec.name, spec.failure) {
                runCiWorkload(spec)
            }
        }
    }
    if (!branches.isEmpty()) {
        branches.failFast = true
    }
    return branches
}

def runCiWorkload(Map spec) {
    switch (spec.type) {
        case 'build':
            runClippyAndBuild(spec.platform, spec.defconfig ?: defconfigForPlatform(spec.platform))
            break
        case 'dylint':
            runDylintCheck(spec.name, spec.platform, spec.defconfig, spec.lockStat ?: false)
            break
        case 'doc':
            runDocStage(spec.arch)
            break
        case 'build_artifact':
            runBuildArtifact(spec.arch)
            break
        case 'unittest_build':
            runUnittestBuildArtifact(spec.arch)
            break
        case 'runtime_run':
            runRuntimeTests(spec.arch)
            break
        case 'unittest_run':
            runUnitTestStage(spec.arch)
            break
        case 'tee_run':
            teeResults[spec.arch] = runTeeStorageTest(spec.arch)
            break
        case 'host_tests':
            runHostTests(spec.arch)
            break
        default:
            error("Unsupported CI stage type: ${spec.type}")
    }
}

def runParallelCiStage(String stageName, String failedDetail, Closure body) {
    stage(stageName) {
        runCiStage(stageName, failedDetail, false) {
            giteeEnsureCheckRunStarted(stageName)
            body.call()
        }
    }
}

def withCleanSourceWorkspace(String relativePath, Closure body) {
    ws("${ciWorkRoot()}/${relativePath}") {
        def stageWorkspace = pwd()
        deleteDir()
        restoreSource()
        body.call(stageWorkspace)
    }
}

def ensureArchLegToolchains(String archLabel, String stageName) {
    ciSh(stageName, "Ensure toolchains on ${archLabel} leg", """
cd '${ciSourceDir()}'
flock -x /usr/local/rustup/toolchains/.jenkins-install.lock \\
  scripts/ci/check_build_environment.sh --leg '${archLabel}'
""")
}

def runCiArchLeg(String archLabel) {
    def legError = null
    try {
        def setupName = ciArchSetupStageName(archLabel)
        stage(setupName) {
            runCiStage(setupName, ciFailureDetail(setupName), false) {
                giteeEnsureCheckRunStarted(setupName)
                initStageLog(setupName)
                ensureArchLegToolchains(archLabel, setupName)
                prepareRootfsCacheForArch(archLabel, setupName)
            }
        }

        def buildStages = ciBuildStagesForArch(archLabel)
        if (!buildStages.isEmpty()) {
            stage("Build: ${archLabel}") {
                parallel ciParallelBranchesForStages(buildStages)
            }
        }

        def runStages = ciRunStagesForArch(archLabel)
        if (!runStages.isEmpty()) {
            stage("Run & Test: ${archLabel}") {
                parallel ciParallelBranchesForStages(runStages)
            }
        }
    } catch (e) {
        legError = e
    } finally {
        def collectError = null
        try {
            finishArchOutputCollection(archLabel)
        } catch (e) {
            collectError = e
        }
        if (collectError != null) {
            legError = legError ?: collectError
        }
    }
    if (legError != null) {
        throw legError
    }
}

def ciArchLegBranches() {
    def branches = [:]

    ciMatrixArchitectures().each { arch ->
        def archLabel = arch.toString()
        branches["${archLabel} @ ${guestAgentLabelForArch(archLabel)}"] = {
            withArchCiAgent(archLabel) {
                runCiArchLeg(archLabel)
            }
        }
    }

    if (branches.isEmpty()) {
        error('No Arch CI branches configured')
    }

    branches.failFast = true
    return branches
}

// ==========================================================================
// Section 5: workload runners - checks, builds, tests, artifacts, coverage, docs, TEE
// ==========================================================================

def checkBuildEnvironment() {
    initStageLog(setupStageName())
    withCleanSourceWorkspace('env-check') {
        ciSh(setupStageName(), 'Install rustfmt toolchain', """
flock -x /usr/local/rustup/toolchains/.jenkins-install.lock \\
  scripts/ci/check_build_environment.sh --fmt
""")
    }
}

def runRustfmt() {
    initStageLog(rustfmtStageName())
    withCleanSourceWorkspace('rustfmt') {
        ciSh(rustfmtStageName(), 'Check Rust formatting',
            "cargo +\"${AUX_RUST_TOOLCHAIN}\" fmt --all --check")
    }
}

def runClippyAndBuild(String platform, String defconfigPath) {
    def stageName = "Build Check: ${platform}"
    initStageLog(stageName)
    def buildTargetDir = targetDirForBuild(platform)
    withCleanSourceWorkspace("clippy-build-${platform}") {
        withEnv(["TARGET_DIR=${buildTargetDir}"]) {
            ciSh(stageName, "Clippy and build ${platform}", """
cp ${defconfigPath} .config
make defconfig
make clippy
stdbuf -oL -eL make build
""")
        }
    }
}

/**
 * Build and run the workspace host `#[test]` suites on the x86_64 native leg.
 * Both steps are blocking, like every other test leg.
 *
 * `make check_host_tests` compiles every host test target (`--tests --no-run`) and
 * runs first: it catches a suite that does not even build, which no other gate sees,
 * because `make clippy` and the unittest lane never build `cfg(test)` code.
 * `make host-tests` then executes them.
 *
 * This stage used to swallow its failures behind a `hostTestsBlocking()` switch that
 * returned false, which is how a change whose host tests could not compile reached
 * main. Do not reintroduce a bypass here; a crate that cannot build or link its host
 * tests yet belongs in the SKIP table of `scripts/ci/run_host_tests.sh` with the
 * reason and the remediation named, so the exemption stays per-crate and visible
 * instead of silencing the whole stage.
 */
def runHostTests(String arch) {
    def stageName = "Host Tests: ${arch}"
    initStageLog(stageName)
    withCleanSourceWorkspace("host-tests-${arch}") {
        withEnv(["TARGET_DIR=${targetDirForArch(arch)}"]) {
            ciSh(stageName, "Run host tests ${arch}", """
cp platforms/kplat-${arch}/qemu_defconfig .config
make defconfig
make check_host_tests
make host-tests
""")
        }
    }
}

/** Code facts of the normal-graph Dylint scan, per platform, relative to the leg root. */
def factsArtifactRoot() { return 'artifacts/facts' }

/** xkmake option naming the commit the facts describe, when known. */
def factsCommitArg() {
    def head = resolveHeadSha()
    return head ? "--facts-commit ${head}" : ''
}

def runDylintCheck(String stageName, String platform, String defconfigPath, boolean lockStat) {
    initStageLog(stageName)
    def dylintTargetDir = targetDirForDylint(platform)
    def factsDir = "${rootWorkspace()}/${factsArtifactRoot()}/${platform}"
    // A pull request records its merge base with the target branch, which the
    // Source stage fetched into the snapshot.
    def factsBaseRef = ''
    if (env.giteePullRequestIid?.trim()) {
        def remote = isForkPullRequest() ? 'upstream' : 'origin'
        factsBaseRef = "${remote}/${env.giteeTargetBranch ?: env.DEFAULT_BRANCH}"
    }
    // cfg(unittest) alone does not select optional test-only Cargo dependencies.
    // Keep the normal graph scan and cover the unittest graph on both platforms.
    def unittestScan = """
make UNITTEST=y clippy
make UNITTEST=y dylint
"""
    // Lock statistics switch static_lock! to its registering proc macro and
    // compile the stats lock paths; no other CI configuration enables them.
    def lockStatScan = lockStat ? """
printf 'KFEAT_LOCK_STAT=y\\n' >> .config
make olddefconfig
grep -qx 'KFEAT_LOCK_STAT=y' .config
make dylint
""" : ''
    // XKERNEL_FACTS and XKERNEL_FACTS_DEPS stay 1 for every scan of the stage:
    // rustc tracks the first and Cargo fingerprints the rustc wrapper the
    // second installs, so switching them between scans would re-check the
    // crates. Only the first scan packs the facts, dependencies included. A
    // failure before that scan still leaves a status for xreview.
    try {
        withCleanSourceWorkspace("dylint-${platform}") {
            withEnv([
                "TARGET_DIR=${dylintTargetDir}",
                'XKERNEL_FACTS=1',
                'XKERNEL_FACTS_DEPS=1',
                "_CI_FACTS_DIR=${factsDir}",
                "_CI_FACTS_BASE_REF=${factsBaseRef}",
            ]) {
                ciSh(stageName, "Dylint check ${platform}", """
facts_early_failure() {
    if [ ! -f "\${_CI_FACTS_DIR}/status.json" ]; then
        mkdir -p "\${_CI_FACTS_DIR}"
        printf '{"schema":"xkernel-facts-status/1","status":"failed","reason":"build","detail":"the dylint stage failed before the facts scan"}\n' \
            > "\${_CI_FACTS_DIR}/status.json"
    fi
}
trap facts_early_failure EXIT
facts_base=''
if [ -n "\${_CI_FACTS_BASE_REF:-}" ]; then
    facts_base=\$(git merge-base HEAD "\${_CI_FACTS_BASE_REF}" 2>/dev/null || true)
fi
scripts/ci/check_dylint_environment.sh
cp ${defconfigPath} .config
make defconfig
make dylint_test
make dylint FACTS_OUT="\${_CI_FACTS_DIR}" \
    XKMAKE_ARGS="${factsCommitArg()}\${facts_base:+ --facts-base \${facts_base}}"
${unittestScan}${lockStatScan}""")
            }
        }
    } finally {
        // Export the facts as soon as the stage ends, on every outcome, so
        // xreview can fetch them while the rest of the build runs. The files
        // live under the root workspace; the Post archive stays as a safety
        // net. An archive failure must never fail the stage.
        try {
            dir(rootWorkspace()) {
                archiveArtifacts artifacts: "${factsArtifactRoot()}/${platform}/**/*",
                    allowEmptyArchive: true, fingerprint: false
            }
        } catch (e) {
            echo "Early facts archive for ${platform} failed: ${e.message}"
        }
    }
}

def runBuildArtifact(String arch) {
    def platform = "kplat-${arch}"
    def stageName = "Build Artifact: ${platform}"
    initStageLog(stageName)
    def runtimeTargetDir = targetDirForArch(arch)
    // Vendored dependencies are outside workspace host-test discovery. This stage
    // uses native agents, so architecture-specific register fixtures can execute.
    def vendorCheck = arch == 'x86_64' ? 'make check_x2apic check_uart check_intrusive_collections' :
        (arch == 'aarch64' ? 'make check_gic' : '')

    withCleanSourceWorkspace("build-artifact-${arch}") {
        withEnv(["TARGET_DIR=${runtimeTargetDir}"]) {
            ciSh(stageName, "Clippy and build ${platform}", """
cp platforms/${platform}/qemu_defconfig .config
make defconfig
${vendorCheck}
make clippy
stdbuf -oL -eL make build
""")
            publishKernelArtifact(artifactNameForNormal(arch), platform)
        }
    }
}

def runUnittestBuildArtifact(String arch) {
    def platform = "kplat-${arch}"
    def stageName = "Build Artifact: ${platform} unittest"
    initStageLog(stageName)
    def unittestTargetDir = targetDirForUnittest(arch)

    withCleanSourceWorkspace("build-artifact-${arch}-unittest") {
        withEnv(["TARGET_DIR=${unittestTargetDir}", coverageEnableEnv()]) {
            ciSh(stageName, "Build unittest artifact ${platform}", """
cp platforms/${platform}/qemu_defconfig .config
scripts/ci/prepare_unittest_config.sh .config
make defconfig
stdbuf -oL -eL make UNITTEST=y VSOCK=n NET=n build
""")
            publishKernelArtifact(artifactNameForUnittest(arch), platform)
        }
    }
}

def publishKernelArtifact(String artifactName, String platform) {
    def artifactDir = "${ciArtifactRoot()}/${artifactName}"
    sh label: "Publish artifact ${artifactName}", script: """#!/bin/bash
set -euo pipefail
artifact_dir='${artifactDir}'
rm -rf "\${artifact_dir}"
mkdir -p "\${artifact_dir}"
cp .config auto.conf autoconf.h "\${artifact_dir}/"
shopt -s nullglob
for image in xkernel_*; do
    cp "\${image}" "\${artifact_dir}/"
done
# Archive the xkmake bundle (release images + manifest, and any runtime
# state such as OVMF vars) so later test stages can `xkmake run --no-build`
# without relying on a shared TARGET_DIR mount across agents.
bundle_src="\${TARGET_DIR}/xkmake/${platform}"
if [ -d "\${bundle_src}" ]; then
    tar -cf "\${artifact_dir}/bundle.tar" -C "\${TARGET_DIR}/xkmake" "${platform}"
else
    echo "warning: xkmake bundle dir not found at \${bundle_src}; skipping bundle archive" >&2
fi
"""
}

def restoreKernelArtifact(String artifactName) {
    def artifactDir = "${ciArtifactRoot()}/${artifactName}"
    // Restores workspace-level runtime inputs (.config, generated Kconfig
    // side files, final xkernel_* images) plus the xkmake bundle archived by
    // publishKernelArtifact (bundle.tar), so `xkmake run --no-build` works
    // even when build and test stages do not share a TARGET_DIR mount.
    sh label: "Restore artifact ${artifactName}", script: """#!/bin/bash
set -euo pipefail
artifact_dir='${artifactDir}'
if [ ! -d "\${artifact_dir}" ]; then
    echo "artifact not found: \${artifact_dir}" >&2
    exit 1
fi
cp "\${artifact_dir}/.config" .
cp "\${artifact_dir}/auto.conf" .
cp "\${artifact_dir}/autoconf.h" .
shopt -s nullglob
for image in "\${artifact_dir}"/xkernel_*; do
    cp "\${image}" .
done
# Restore the xkmake bundle (release/ + runtime/) under TARGET_DIR/xkmake
# so `xkmake run --no-build` finds a compatible bundle.
bundle_tar="\${artifact_dir}/bundle.tar"
if [ -f "\${bundle_tar}" ]; then
    mkdir -p "\${TARGET_DIR}/xkmake"
    tar -xf "\${bundle_tar}" -C "\${TARGET_DIR}/xkmake"
fi
"""
}

def runRuntimeTests(String arch) {
    def platform = "kplat-${arch}"
    def stageName = "Runtime Test: ${platform}"
    def stageLog = stageLogFile(stageName)
    initStageLog(stageName)
    def runtimeTargetDir = targetDirForArch(arch)

    withCleanSourceWorkspace("runtime-${arch}") {
        withEnv(["TARGET_DIR=${runtimeTargetDir}", "STAGE_LOG=${stageLog}"]) {
            restoreKernelArtifact(artifactNameForNormal(arch))
            dir('test-harness') {
                gitCheckoutPublic(env.TEST_HARNESS_REPO, env.TEST_HARNESS_BRANCH, true)

                withEnv(["XKERNEL_REMOTE=${pwd()}/..", "ARCH=${arch}",
                         "STARRY_SKIP_BUILD=1",
                         "ROOTFS_CACHE_DIR=${env.ROOTFS_CACHE_DIR}",
                         "GUEST_CASES_TARGET_DIR=${targetDirForGuestCases(arch)}",
                         "JOBS=${env.HARNESS_JOBS}"]) {
                    ciSh(stageName, "Run starry-test-harness ${arch}",
                        'stdbuf -oL -eL make ci-test run')
                }
            }
        }
    }
}

def runUnitTestStage(String arch) {
    def platform = "kplat-${arch}"
    def stageName = "Unit Tests: ${platform}"
    def stageLog = stageLogFile(stageName)
    initStageLog(stageName)
    def unittestTargetDir = targetDirForUnittest(arch)

    withCleanSourceWorkspace("unittest-${arch}") {
        withEnv([
            "TARGET_DIR=${unittestTargetDir}",
            "STAGE_LOG=${stageLog}",
            "SKIP_KERNEL_BUILD=1",
            coverageEnableEnv(),
        ]) {
            restoreKernelArtifact(artifactNameForUnittest(arch))
            runUnitTests(arch)
            if (coverageEnabled()) {
                generateCoverageHtml(arch, unittestTargetDir)
                copyCoverageToWorkspace(arch, unittestTargetDir)
            } else {
                echo "ENABLE_COVERAGE=false: skipping coverage HTML/artifact collection for ${arch}"
            }
        }
    }
}

def runUnitTests(String arch) {
    sh label: "Unit tests ${arch}", script: """#!/bin/bash
set -euo pipefail
scripts/ci/run_unit_tests.sh '${arch}'
"""
}

def generateCoverageHtml(String arch, String baseDir = targetDirForArch(arch)) {
    def triple = targetTripleFor(arch)
    def covInfo = "${baseDir}/${triple}/release/coverage.info"
    def htmlOut = "${baseDir}/${triple}/release/coverage-html"
    sh label: "Generate coverage HTML ${arch}", script: """#!/bin/bash
set -euo pipefail
if [ ! -f "${covInfo}" ]; then
    echo "No coverage.info found, skipping HTML report"
    exit 0
fi
if ! command -v genhtml &>/dev/null; then
    echo "genhtml not found. Please install lcov in the CI builder image."
    exit 1
fi
genhtml "${covInfo}" --output-directory "${htmlOut}" --title "x-kernel coverage (${arch})"
echo "HTML coverage report generated at ${htmlOut}/"
"""
}

def copyCoverageToWorkspace(String arch, String baseDir = targetDirForArch(arch)) {
    def triple = targetTripleFor(arch)
    def srcDir = "${baseDir}/${triple}/release"
    def outputDir = "${rootWorkspace()}/artifacts/coverage/${arch}"
    withEnv(["_CI_COVERAGE_OUTPUT=${outputDir}"]) {
        sh label: "Collect coverage artifacts ${arch}", script: """#!/bin/bash
set -euo pipefail
mkdir -p "\${_CI_COVERAGE_OUTPUT}"
for f in coverage-html coverage.info coverage.xml coverage.txt; do
    src="${srcDir}/\${f}"
    if [ -e "\${src}" ]; then
        cp -r "\${src}" "\${_CI_COVERAGE_OUTPUT}/"
    fi
done
"""
    }
}

def collectCoverageSummary() {
    def rows = []
    ['x86_64', 'aarch64'].each { arch ->
        try {
            def covFile = "${rootWorkspace()}/artifacts/coverage/${arch}/coverage.txt"
            def content = sh(label: "Read coverage summary ${arch}", script: "cat '${covFile}' 2>/dev/null || true", returnStdout: true).trim()
            if (content) {
                def lines = content.split('\n')
                def totalLine = lines.find { it.contains('TOTAL') }
                if (totalLine) {
                    def cols = totalLine.trim().split(/\s+/)
                    if (cols.size() >= 10) {
                        rows.add("| ${arch} | ${cols[9]} | ${cols[6]} | ${cols[3]} | ${cols[7]} | ${cols[8]} |")
                    }
                }
            }
        } catch (e) {
            // skip
        }
    }
    if (rows.isEmpty()) return ''
    def header = "| 架构 | 行覆盖率 | 函数覆盖率 | 区域覆盖率 | 总行数 | 未覆盖行 |\n|------|---------|-----------|-----------|--------|---------|"
    return header + '\n' + rows.join('\n')
}

def runDocStage(String arch) {
    def stageName = "Doc Check: ${arch}"
    initStageLog(stageName)
    def docTargetDir = targetDirForDoc(arch)

    withCleanSourceWorkspace("doc-${arch}") {
        withEnv(["TARGET_DIR=${docTargetDir}"]) {
            ciSh(stageName, "Prepare config for docs ${arch}", """
cp ${defconfigFor(arch)} .config
make defconfig
""")
            runDocs(stageName)
            copyDocArtifactsToWorkspace(docTargetDir, arch)
        }
    }
}

def runDocs(String stageName) {
    ciSh(stageName, 'Generate Rust docs', 'make doc')
}

def copyDocArtifactsToWorkspace(String targetDir, String arch) {
    def targetTriple = targetTripleFor(arch)
    def outputDir = "${rootWorkspace()}/artifacts/docs/${arch}"
    withEnv(["_CI_DOC_OUTPUT=${outputDir}"]) {
        sh label: 'Collect doc artifacts', script: """#!/bin/bash
set -euo pipefail
doc_src="${targetDir}/${targetTriple}/doc"
if [ ! -d "\${doc_src}" ]; then
    echo "No doc directory found at \${doc_src}"
    exit 1
fi
mkdir -p "\${_CI_DOC_OUTPUT}"
cp -r "\${doc_src}" "\${_CI_DOC_OUTPUT}/"
echo "Rust docs collected at artifacts/docs/${arch}/doc/index.html"
"""
    }
}

def prepareRootfsCacheForArch(String arch, String stageName) {
    dir(env.HARNESS_ROOTFS_DIR) {
        gitCheckoutPublic(env.TEST_HARNESS_REPO, env.TEST_HARNESS_BRANCH, true)
    }
    ciSh(stageName, "Prepare rootfs cache ${arch}",
        "'${ciSourceDir()}/scripts/ci/prepare_rootfs_cache.sh' '${arch}'")
}

def teePortFor(String arch) {
    def base = arch == 'x86_64' ? 21000 : 21100
    def build = env.BUILD_NUMBER?.toInteger() ?: 1
    return firstFreeTcpPort(base + ((build % 50) * 2), 80)
}

def firstFreeTcpPort(int startPort, int attempts) {
    return sh(label: 'Allocate TEE hostfwd port', script: """#!/bin/bash
set -euo pipefail
python3 - '${startPort}' '${attempts}' <<'PY'
import socket
import sys

start = int(sys.argv[1])
attempts = int(sys.argv[2])
for port in range(start, start + attempts):
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
        sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        try:
            sock.bind(('127.0.0.1', port))
        except OSError:
            continue
        print(port)
        raise SystemExit(0)
raise SystemExit(f'no free TCP port in [{start}, {start + attempts})')
PY
""", returnStdout: true).trim().toInteger()
}

def teeVsockCidFor(String arch) {
    def archOffset = arch == 'x86_64' ? 1 : 2
    def build = env.BUILD_NUMBER?.toInteger() ?: 1
    return 100000000 + (build * 10) + archOffset
}

def runTeeStorageTest(String arch) {
    def stageName = "TEE Tests: ${arch}"
    initStageLog(stageName)
    def result = [arch: arch, passed: 0, failed: 0, status: 'unknown', errorSnippet: '', missingApps: []]
    def teeTargetDir = targetDirForArch(arch)
    def teeHostfwdPort = teePortFor(arch)
    def teeVsockCid = teeVsockCidFor(arch)
    def testBins = teeTestBinaries()

    withCleanSourceWorkspace("tee-test-${arch}") { stageWorkspace ->
        withEnv(["TARGET_DIR=${teeTargetDir}",
                 "HOSTFWD_PORT=${teeHostfwdPort}",
                 "VSOCK_CID=${teeVsockCid}",
                 "TEE_TEST_BINS=${testBins.join(' ')}",
                 "SKIP_KERNEL_BUILD=1"]) {
            restoreKernelArtifact(artifactNameForNormal(arch))
            ciSh(stageName, "Run TEE tests ${arch}",
                "scripts/ci/run_tee_storage_test.sh '${arch}'")
        }

        def logText = readFile("${stageWorkspace}/tee-test-output.log")
        result.passed = logText.split('<<< test success', -1).length - 1
        result.failed = logText.split('<<< test failed', -1).length - 1
        result.missingApps = testBins.findAll { app ->
            !logText.contains("tee_init: /tee/${app} exited with exit status: 0")
        }

        if (logText.contains('TEE_RESULT: TIMEOUT')) {
            result.status = 'timeout'
            result.errorSnippet = "QEMU 运行超时（1200s），测试未能完成\\n通过: ${result.passed}，失败: ${result.failed}"
        } else if (logText.contains('TEE_RESULT: QEMU_ERROR')) {
            result.status = 'failed'
            result.errorSnippet = extractSnippet(logText, 'TEE_RESULT: QEMU_ERROR', 5)
        } else if (logText.contains('panicked at')) {
            result.status = 'panic'
            result.errorSnippet = extractSnippet(logText, 'panicked at', 8)
        } else if (result.failed > 0) {
            result.status = 'failed'
            result.errorSnippet = extractSnippet(logText, '<<< test failed', 5)
        } else if (!result.missingApps.isEmpty()) {
            result.status = 'incomplete'
            result.errorSnippet = "以下 TEE 测试未成功退出: ${result.missingApps.join(', ')}"
        } else if (result.passed > 0) {
            result.status = 'passed'
        } else {
            result.status = 'no_output'
            result.errorSnippet = '未检测到任何测试输出，QEMU 可能未正常启动'
        }

        if (result.status != 'passed') {
            error("TEE Tests ${arch}: ${result.status} (passed=${result.passed}, failed=${result.failed})")
        }
    }

    return result
}

def extractSnippet(String log, String keyword, int contextLines) {
    def lines = log.split('\n')
    def snippetLines = []
    for (int i = 0; i < lines.size(); i++) {
        if (lines[i].contains(keyword)) {
            def from = Math.max(0, i - 2)
            def to = Math.min(lines.size() - 1, i + contextLines)
            for (int j = from; j <= to; j++) {
                snippetLines << lines[j]
            }
            if (snippetLines.size() >= 30) break
        }
    }
    return snippetLines.take(30).join('\n')
}

// ==========================================================================
// Section 6: source checkout and PR context
// ==========================================================================

def restoreReplayGiteeEnv() {
    if (env.giteePullRequestIid?.trim()) return
    try {
        def cause = currentBuild.rawBuild?.getCause(
            org.jenkinsci.plugins.workflow.cps.replay.ReplayCause)
        if (!cause) return
        def originalEnv = cause.getOriginal()
            .getEnvironment(hudson.model.TaskListener.NULL)
        ['giteePullRequestIid', 'giteePullRequestId',
         'giteePullRequestTargetProjectId', 'giteePullRequestLastCommit',
         'giteeAfterCommitSha', 'giteeSourceBranch',
         'giteeTargetBranch', 'giteeTargetNamespace', 'giteeTargetRepoName',
         'giteeSourceNamespace', 'giteeSourceRepoName', 'GIT_COMMIT'].each { key ->
            def val = originalEnv?.get(key)?.trim()
            if (val) env."${key}" = val
        }
        if (env.giteePullRequestIid?.trim()) {
            echo "Replay detected: restored PR context from build #${cause.getOriginalNumber()}"
        }
    } catch (e) {
        echo "Replay context restore skipped: ${e.message}"
    }
}

def prepareSource() {
    initStageLog(sourceStageName())
    ws(ciSourceDir()) {
        deleteDir()
        checkoutProject()
        env.GIT_COMMIT = sh(label: 'Resolve checked-out commit', script: 'git rev-parse HEAD', returnStdout: true).trim()
        echo "Checked out HEAD: ${env.GIT_COMMIT}"
        if (env.giteePullRequestIid?.trim()) {
            checkNotDiverged(sourceStageName())
        }
    }
}

def checkoutProject() {
    if (env.giteePullRequestIid?.trim()) {
        def sourceRepo = env.giteeSourceRepoHttpUrl ?: env.PROJECT_REPO
        def sourceBranch = env.giteeSourceBranch
        if (!sourceBranch?.trim()) {
            error('giteeSourceBranch is required for a Gitee PR build')
        }
        gitCheckoutPublic(sourceRepo, sourceBranch)
        return
    }

    gitCheckoutPublic(env.PROJECT_REPO, env.DEFAULT_BRANCH)
}

def gitCheckoutPublic(String repoUrl, String branch, boolean shallow = false) {
    if (!repoUrl?.trim()) {
        error('Repository URL is required')
    }
    if (!branch?.trim()) {
        error('Repository branch is required')
    }

    withEnv([
        "_CI_CHECKOUT_REPO=${repoUrl.trim()}",
        "_CI_CHECKOUT_BRANCH=${branch.trim()}",
        "_CI_CHECKOUT_SHALLOW=${shallow}",
    ]) {
        sh(label: 'Checkout source branch', script: '''#!/bin/bash
set -euo pipefail

git check-ref-format "refs/heads/${_CI_CHECKOUT_BRANCH}" >/dev/null
git init --quiet .
git remote add origin "${_CI_CHECKOUT_REPO}"

refspec="+refs/heads/${_CI_CHECKOUT_BRANCH}:refs/remotes/origin/${_CI_CHECKOUT_BRANCH}"
depth_args=()
if [[ "${_CI_CHECKOUT_SHALLOW}" == true ]]; then
    depth_args=(--depth=1)
fi
fetch_ok=false
for attempt in 1 2 3; do
    if git fetch \
        --force \
        --prune \
        --no-tags \
        --no-recurse-submodules \
        "${depth_args[@]}" \
        origin "${refspec}"; then
        fetch_ok=true
        break
    fi
    if [[ "${attempt}" -lt 3 ]]; then
        delay=$((attempt * 5))
        echo "Source fetch failed (attempt ${attempt}/3); retrying in ${delay}s" >&2
        sleep "${delay}"
    fi
done

if [[ "${fetch_ok}" != true ]]; then
    echo "Source fetch failed after 3 attempts" >&2
    exit 1
fi

remote_ref="refs/remotes/origin/${_CI_CHECKOUT_BRANCH}"
git checkout --quiet --force -B "${_CI_CHECKOUT_BRANCH}" "${remote_ref}"
git reset --quiet --hard "${remote_ref}"
'''
        )
    }
}

def restoreSource() {
    withEnv(["_CI_SOURCE_DIR=${ciSourceDir()}"]) {
        sh label: 'Restore source snapshot', script: '''#!/bin/bash
set -euo pipefail
tar cf - -C "${_CI_SOURCE_DIR}" . | tar xf -
'''
    }
}

def checkNotDiverged(String stageName = '') {
    def targetBranch = env.giteeTargetBranch ?: env.DEFAULT_BRANCH
    def forkPr = isForkPullRequest()
    def remoteName = forkPr ? 'upstream' : 'origin'
    def teeLine = stageName ? stageLogTeeLine(stageName) : ''
    def result
    def targetRepo = targetRepoUrl()

    withEnv([
        "_CI_TARGET_BRANCH=${targetBranch}",
        "_CI_TARGET_REPO=${targetRepo}",
        "_CI_REMOTE_NAME=${remoteName}",
        "_CI_FORK_PR=${forkPr}",
    ]) {
        result = sh(label: 'Check PR branch is rebased', script: """#!/bin/bash
set -euo pipefail
${teeLine}
if [ "\${_CI_FORK_PR}" = "true" ]; then
    if git remote get-url upstream >/dev/null 2>&1; then
        git remote set-url upstream "\${_CI_TARGET_REPO}"
    else
        git remote add upstream "\${_CI_TARGET_REPO}"
    fi
fi
git fetch "\${_CI_REMOTE_NAME}" "\${_CI_TARGET_BRANCH}" \
    --quiet --no-recurse-submodules --no-tags
BASE=\$(git merge-base HEAD "\${_CI_REMOTE_NAME}/\${_CI_TARGET_BRANCH}")
TARGET=\$(git rev-parse "\${_CI_REMOTE_NAME}/\${_CI_TARGET_BRANCH}")
if [ "\$BASE" != "\$TARGET" ]; then
    echo "DIVERGED"
fi
""", returnStdout: true).trim()
    }

    if (result == 'DIVERGED') {
        error("该 PR 未包含目标分支 `${targetBranch}` 的最新提交，请先执行 rebase 后再重新提交。")
    }
}

def isForkPullRequest() {
    return normalizeRepoId(sourceRepoUrl()) != normalizeRepoId(targetRepoUrl())
}

def sourceRepoUrl() {
    def http = env.giteeSourceRepoHttpUrl?.trim()
    if (http) return http
    def ns = env.giteeSourceNamespace?.trim()
    def repo = env.giteeSourceRepoName?.trim()
    if (ns && repo) return "https://gitee.com/${ns}/${repo}"
    return env.PROJECT_REPO
}

def targetRepoUrl() {
    def ns = env.giteeTargetNamespace?.trim()
    def repo = env.giteeTargetRepoName?.trim()
    if (ns && repo) {
        return "https://gitee.com/${ns}/${repo}"
    }
    return env.PROJECT_REPO
}

def normalizeRepoId(String urlOrPath) {
    if (!urlOrPath?.trim()) return ''
    return urlOrPath.trim().toLowerCase()
        .replaceFirst(/^https?:\\/\\/(oauth2:[^@]+@)?/, '')
        .replaceFirst(/\\.git$/, '')
        .replaceAll('/+$', '')
}

// ==========================================================================
// Section 7: stash transfer, arch outputs and CI meta issues
// ==========================================================================

/** Legs: source tree + Gitee check-run ids (no stage-logs; those come from arch output stashes). */
def stashCiSourceSnapshot() {
    stash name: ciSourceStashName(),
        includes: '.ci/source/**,.ci/gitee/**',
        useDefaultExcludes: false,
        allowEmpty: false
}

/** Post finalize: Gitee state, CI scripts, Prepare stage logs (small). */
def stashCiPostMeta() {
    stash name: ciPostMetaStashName(),
        includes: '.ci/gitee/**,.ci/source/scripts/ci/**,.ci/stage-logs/**',
        useDefaultExcludes: false,
        allowEmpty: true
    env.CI_POST_META_STASHED = 'true'
}

/** Register Gitee check id before stash so Post meta unstash includes it in check-ids.json. */
def beginPrepareStashStage(String stageName) {
    initStageLog(stageName)
    giteeEnsureCheckRunStarted(stageName)
}

def completePrepareStashOutcome(String stageName, Throwable err = null) {
    if (err != null) {
        def detail = buildFailureDetail(stageName, ciFailureDetail(stageName), err)
        ciResults[stageName] = [status: 'failed', detail: detail]
        def logPath = stageLogFile(stageName)
        if (env.ROOT_WS?.trim() && detail?.trim()) {
            writeFile file: logPath, text: "${detail}\n", encoding: 'UTF-8'
        }
    } else {
        ciResults[stageName] = [status: 'passed']
    }
    ciFinishGiteeStage(stageName, ciResults, ciFailureDetail(stageName))
}

def stashArchCiOutputs(String arch) {
    def includes = [
        '.ci/stage-logs/**',
        '.ci/work/runtime-*/test-harness/logs/**',
        '.ci/work/**/unittest-output.log',
        '.ci/work/**/tee-test-output.log',
        '.ci/work/**/artifacts/**',
        "${factsArtifactRoot()}/**",
    ]
    if (coverageEnabled()) {
        includes.addAll([
            "artifacts/coverage/${arch}/coverage.txt",
            "artifacts/coverage/${arch}/coverage.info",
            "artifacts/coverage/${arch}/coverage.xml",
        ])
    }
    stash name: ciArchOutputStashName(arch),
        includes: includes.join(','),
        useDefaultExcludes: false,
        allowEmpty: true
}

def archiveLegHeavyArtifacts(String archLabel) {
    def patterns = []
    if (coverageEnabled()) {
        patterns << "artifacts/coverage/${archLabel}/**"
    }
    if (docCheckEnabled()) {
        patterns << "artifacts/docs/${archLabel}/**"
    }
    if (!patterns) {
        return
    }
    archiveArtifacts artifacts: patterns.join(','), allowEmptyArchive: true
}

def finishArchOutputCollection(String archLabel) {
    def stageName = ciArchCollectStageName(archLabel)
    stage(stageName) {
        runCiStage(stageName, ciFailureDetail(stageName), false) {
            giteeEnsureCheckRunStarted(stageName)
            initStageLog(stageName)
            def problems = []
            try {
                stashArchCiOutputs(archLabel)
            } catch (e) {
                problems << "架构输出 stash 失败: ${e.message}"
            }
            try {
                archiveLegHeavyArtifacts(archLabel)
            } catch (e) {
                problems << "重制品归档失败: ${e.message}"
            }
            if (problems) {
                error(problems.join('\n'))
            }
        }
    }
}

def restoreStashedArchCiOutputs() {
    ciMatrixArchitectures().each { arch ->
        try {
            unstash ciArchOutputStashName(arch.toString())
        } catch (e) {
            echo "Arch output stash missing for ${arch}: ${e.message}"
        }
    }
}

def restoreCiPostMetaFromStash() {
    try {
        unstash ciPostMetaStashName()
        env.CI_POST_META_RESTORED = 'true'
    } catch (e) {
        env.CI_POST_META_RESTORED = 'false'
        def msg = "Post meta unstash failed: ${e.message}"
        echo msg
        recordCiMetaIssue(msg)
    }
}

def recordCiMetaIssue(String msg) {
    def text = msg?.trim()
    if (!text) {
        return
    }
    if (!env.giteePullRequestIid?.trim()) {
        echo "CI meta issue (non-PR build, not surfaced in comment): ${text}"
        return
    }
    echo "CI meta issue: ${text}"
    if (!ciMetaIssues.contains(text)) {
        ciMetaIssues << text
    }
}

/** After PR comment is posted so buildCiComment can include meta warnings. */
def applyDeferredCiMetaUnstable() {
    if (!env.giteePullRequestIid?.trim() || ciMetaIssues.isEmpty()) {
        return
    }
    if (currentBuild.currentResult == 'SUCCESS') {
        unstable(ciMetaIssues.join('; '))
    } else {
        echo "CI meta issues (build already ${currentBuild.currentResult}): ${ciMetaIssues.join('; ')}"
    }
}

def giteeFinalizeScriptMissingMessage() {
    if (env.CI_POST_META_RESTORED == 'false') {
        return 'Post meta unstash failed; CI scripts unavailable for Gitee finalize'
    }
    if (env.CI_POST_META_STASHED == 'true') {
        return 'Post meta was stashed but CI scripts are missing after restore'
    }
    return 'Post meta stash did not complete; CI scripts unavailable for Gitee finalize'
}

// ==========================================================================
// Section 8: Gitee PR reporting - comments, check runs, test status
// ==========================================================================

/** Gitee PR coordinates for API calls; null when this is not a PR build. */
def giteePrContext() {
    def pr = env.giteePullRequestIid?.trim()
    if (!pr) {
        return null
    }
    return [
        pr: pr,
        namespace: env.giteeTargetNamespace?.trim() ?: 'openkylin',
        repo: env.giteeTargetRepoName?.trim() ?: 'x-kernel',
    ]
}

def resolveHeadSha() {
    if (env.GIT_COMMIT?.trim()) return env.GIT_COMMIT.trim()
    if (env.giteePullRequestLastCommit?.trim()) return env.giteePullRequestLastCommit.trim()
    if (env.giteeAfterCommitSha?.trim()) return env.giteeAfterCommitSha.trim()
    if (env.sha?.trim()) return env.sha.trim()
    def sourceCache = ciSourceDir()
    if (env.ROOT_WS?.trim() && fileExists("${sourceCache}/.git")) {
        return withEnv(["_CI_SOURCE_DIR=${sourceCache}"]) {
            sh(
                label: 'Resolve cached source commit',
                script: 'git -C "${_CI_SOURCE_DIR}" rev-parse HEAD',
                returnStdout: true
            ).trim()
        }
    }
    return null
}

def resolveCiScript(String scriptName) {
    def candidates = [
        "${ciSourceDir()}/scripts/ci/${scriptName}",
        "scripts/ci/${scriptName}",
    ]
    for (path in candidates) {
        if (fileExists(path)) {
            return path
        }
    }
    return null
}

def resolveGiteeCheckRunsScript() {
    return resolveCiScript('gitee_check_runs.py')
}

def resolveRuntimeFailedCasesScript() {
    return resolveCiScript('runtime_failed_cases.py')
}

/** 从 Runtime Test stage 名解析 arch；必须属于 runtimeTestArchitectures()。 */
def runtimeArchFromStageName(String stageName) {
    def prefix = 'Runtime Test: kplat-'
    if (!stageName?.startsWith(prefix)) {
        return null
    }
    def arch = stageName.substring(prefix.length())
    return runtimeTestArchitectures().contains(arch) ? arch : null
}

/** Runtime Test 失败时，从 harness last_run.json 生成失败 case 的 artifact 链接。 */
def formatRuntimeFailedCasesMarkdown(String stageName) {
    def scriptPath = resolveRuntimeFailedCasesScript()
    if (!scriptPath) {
        echo "formatRuntimeFailedCasesMarkdown: runtime_failed_cases.py not found"
        return ''
    }
    def arch = runtimeArchFromStageName(stageName)
    if (!arch) {
        return ''
    }
    // Prefer workspace root; script also accepts ciRootDir() (.ci) for Check Run.
    def rootWs = rootWorkspace()
    if (!rootWs?.trim()) {
        return ''
    }
    def stageLogUrl = env.BUILD_URL
        ? "${env.BUILD_URL}artifact/.ci/stage-logs/${sanitizeStageFileName(stageName)}.log"
        : ''
    def outFile = "${ciGiteeRoot()}/failed-cases-${sanitizeStageFileName(stageName)}.md"
    try {
        // Write to a file: python exits 1 when there is no summary/failed case, and
        // combining returnStdout+returnStatus is awkward in Pipeline.
        def status = withEnv([
            "_CI_FAILED_CASES_SCRIPT=${scriptPath}",
            "_CI_ROOT_WS=${rootWs}",
            "_CI_ARCH=${arch}",
            "_CI_STAGE_NAME=${stageName}",
            "_CI_BUILD_URL=${env.BUILD_URL ?: ''}",
            "_CI_STAGE_LOG_URL=${stageLogUrl}",
            "_CI_OUT_FILE=${outFile}",
            "_CI_GITEE_ROOT=${ciGiteeRoot()}",
        ]) {
            sh(
                label: "Format failed cases: ${stageName}",
                script: '''#!/bin/bash
set +e
install -d -m 0700 "${_CI_GITEE_ROOT}"
python3 "${_CI_FAILED_CASES_SCRIPT}" \
  --root-ws "${_CI_ROOT_WS}" \
  --arch "${_CI_ARCH}" \
  --stage-name "${_CI_STAGE_NAME}" \
  --build-url "${_CI_BUILD_URL}" \
  --stage-log-url "${_CI_STAGE_LOG_URL}" \
  --suite ci-test \
  --format markdown \
  >"${_CI_OUT_FILE}" 2>"${_CI_OUT_FILE}.err"
status=$?
if [ -s "${_CI_OUT_FILE}.err" ]; then
  echo "runtime_failed_cases stderr:" >&2
  cat "${_CI_OUT_FILE}.err" >&2
fi
exit "${status}"
''',
                returnStatus: true
            )
        }
        if (status == 0 && fileExists(outFile)) {
            return readFile(outFile).trim()
        }
        echo "formatRuntimeFailedCasesMarkdown: script exit ${status} for ${stageName}"
        return ''
    } catch (e) {
        echo "formatRuntimeFailedCasesMarkdown skipped for ${stageName}: ${e.message}"
        return ''
    }
}

def giteeCheckIdsFile() {
    return "${ciGiteeRoot()}/check-ids.json"
}

def giteeManifestFile(String action, String stageName = null) {
    def label = stageName?.trim() ?: action
    def slug = sanitizeStageFileName("${action}-${label}")
    def unique = java.util.UUID.randomUUID().toString()
    return "${ciGiteeRoot()}/manifests/${slug}-${unique}.json"
}

def prepareGiteeManifestDirectory() {
    withEnv([
        "_GITEE_ROOT=${ciGiteeRoot()}",
        "_GITEE_MANIFEST_DIR=${ciGiteeRoot()}/manifests",
    ]) {
        sh label: 'Prepare Gitee manifest directory', script: '''#!/bin/bash
set -euo pipefail
install -d -m 0700 "${_GITEE_ROOT}" "${_GITEE_MANIFEST_DIR}"
'''
    }
}

/**
 * 调用 scripts/ci/gitee_check_runs.py 处理门禁检查。
 * action: start | finish | start_parallel | ensure_start |
 *         post_finalize | refresh_failed | reorder_sequential
 * manifest 含 sequential_stages / parallel_stages（ciSequentialStageOrder / ciParallelStageOrder）
 */
def giteeCheck(String action, String stageName = null, Map ciResults = null, Map failedStageLogs = null) {
    if (!env.giteePullRequestIid?.trim()) {
        return
    }

    def scriptPath = resolveGiteeCheckRunsScript()
    if (!scriptPath) {
        echo "WARN: scripts/ci/gitee_check_runs.py not found; skip gitee ${action}"
        return
    }

    def headSha = resolveHeadSha()
    if (!headSha) {
        echo "WARN: gitee ${action}${stageName ? " ${stageName}" : ''}: head SHA not available"
        return
    }

    def ctx = giteePrContext()
    def prDbArg = env.giteePullRequestId?.trim() ? "--pr-db-id ${env.giteePullRequestId.trim()}" : "--pr ${ctx.pr}"

    def manifest = [
        action: action,
        stage_name: stageName,
        owner: ctx.namespace,
        repo: ctx.repo,
        head_sha: headSha,
        pr_db_id: env.giteePullRequestId?.trim(),
        pr_iid: env.giteePullRequestIid?.trim(),
        details_url: env.BUILD_URL ?: '',
        ids_file: giteeCheckIdsFile(),
        root_ws: ciRootDir(),
        sequential_stages: ciSequentialStageOrder(),
        parallel_stages: ciParallelStageOrder(),
        ci_results: ciResults ?: [:],
        failed_stage_logs: failedStageLogs ?: [:],
    ]

    def manifestFile = giteeManifestFile(action, stageName)
    prepareGiteeManifestDirectory()
    writeJSON file: manifestFile, json: manifest

    try {
        withCredentials([string(credentialsId: 'gitee-token-secret', variable: 'GITEE_TOKEN')]) {
            sh(label: 'Update Gitee check run', script: """#!/bin/bash
set -euo pipefail
python3 '${scriptPath}' \\
  --owner '${ctx.namespace}' \\
  --repo '${ctx.repo}' \\
  --jenkins-manifest '${manifestFile}' \\
  ${prDbArg} \\
  --details-url '${env.BUILD_URL ?: ''}' || {
  echo "WARNING: Gitee check ${action}${stageName ? " (${stageName})" : ''} failed"
}
""")
        }
    } catch (e) {
        echo "Gitee check ${action}: ${e.message}"
    }
}

def giteeStartCheckRun(String stageName) { giteeCheck('start', stageName) }

def giteeFinishCheckRun(String stageName, Map ciResults, Map failedStageLogs = [:]) {
    giteeCheck('finish', stageName, ciResults, failedStageLogs)
}

/** 保证 ciResults 有状态后再 finish，避免 Gitee 检查一直停在「进行中」。 */
def ciFinishGiteeStage(String stageName, Map results, String failedDetail = null) {
    if (!results[stageName]?.status) {
        results[stageName] = [status: 'failed', detail: failedDetail ?: ciFailureDetail(stageName)]
        echo "WARN: ${stageName} missing ciResults status before Gitee finish"
    }
    giteeFinishCheckRun(stageName, results, [:])
}

def giteeStartParallelCheckRuns() { giteeCheck('start_parallel') }

def giteeEnsureCheckRunStarted(String stageName) { giteeCheck('ensure_start', stageName) }

def giteeFinalizeAllCheckRuns(Map ciResults, Map failedStageLogs = [:]) {
    giteeCheck('post_finalize', null, ciResults, failedStageLogs)
}

def giteeRefreshFailedCheckOutputs(Map ciResults, Map failedStageLogs = [:]) {
    giteeCheck('refresh_failed', null, ciResults, failedStageLogs)
}

def giteeReorderSequentialCheckRuns(Map ciResults, Map failedStageLogs = [:]) {
    giteeCheck('reorder_sequential', null, ciResults, failedStageLogs)
}

def giteePrApi(String method, String endpoint, String label, String extraArgs) {
    def ctx = giteePrContext()
    if (!ctx) return
    try {
        withCredentials([string(credentialsId: 'gitee-token-secret', variable: 'GITEE_TOKEN')]) {
            sh(label: "Update Gitee PR test ${label}", script: """#!/bin/bash
resp=\$(curl -sS -w '\\n%{http_code}' --max-time 15 -X ${method} \
  'https://gitee.com/api/v5/repos/${ctx.namespace}/${ctx.repo}/pulls/${ctx.pr}/${endpoint}' \
  --data-urlencode "access_token=\${GITEE_TOKEN}" ${extraArgs} 2>&1) || true
code=\$(echo "\$resp" | tail -1)
echo "Gitee test ${label}: HTTP \$code"
""")
        }
    } catch (e) {
        echo "Gitee test ${label} skipped: ${e.message}"
    }
}

def giteeTestPass() { giteePrApi('POST', 'test', 'pass', '--data-urlencode \'force=true\'') }

def giteeTestReset() { giteePrApi('PATCH', 'testers', 'reset', '') }

/**
 * Normalize Gitee comment ids for DELETE URLs.
 * readJSON may yield Integer, Long, BigDecimal, or Double. Double.toString()
 * can produce scientific notation; keep only integral forms via plain string
 * parsing so Script Security does not need approvals for Groovy numeric APIs
 * (substring, isLong, size, multiply). BigDecimal(String) / toBigInteger() are
 * avoided for the same reason.
 */
def giteeCommentIdString(Object id) {
    if (id == null) {
        return null
    }
    try {
        // valueOf(Object) is whitelisted and calls toString() inside the JDK,
        // so Double / BigDecimal string forms do not need their own approvals.
        return normalizeIntegralCommentId(String.valueOf(id).trim())
    } catch (e) {
        propagateCiTermination(e)
        return null
    }
}

/** Plain digits, "123.0", or an integral scientific form. null if not an integer. */
def normalizeIntegralCommentId(String raw) {
    if (raw == null) {
        return null
    }
    def s = raw.trim()
    if (s.isEmpty() || s.startsWith('-') || s.size() > 64) {
        return null
    }
    if (s.startsWith('+')) {
        s = s.substring(1)
    }
    def digits = s.isLong() ? s : expandIntegralCommentId(s)
    if (digits == null || !digits.isLong()) {
        return null
    }
    def normalized = digits.replaceFirst('^0+', '')
    return normalized.isEmpty() ? '0' : normalized
}

def expandIntegralCommentId(String s) {
    def expMark = s.indexOf('e')
    def expUpper = s.indexOf('E')
    if (expMark < 0 || (expUpper >= 0 && expUpper < expMark)) {
        expMark = expUpper
    }
    def mantissa = s
    def exp = 0
    if (expMark >= 0) {
        if (expMark == 0) {
            return null
        }
        mantissa = s.substring(0, expMark)
        def expPart = s.substring(expMark + 1)
        if (expPart.startsWith('+')) {
            expPart = expPart.substring(1)
        }
        // Reject a minus exponent here; isInteger() would accept "-1".
        if (expPart.isEmpty() || expPart.startsWith('-') || !expPart.isInteger()) {
            return null
        }
        exp = expPart.toInteger()
        if (exp > 18) {
            return null
        }
    }
    if (mantissa.isEmpty() || !mantissa.matches('[0-9]+(\\.[0-9]+)?')) {
        return null
    }
    def dot = mantissa.indexOf('.')
    def digits = mantissa
    def fracLen = 0
    if (dot >= 0) {
        def whole = mantissa.substring(0, dot)
        def frac = mantissa.substring(dot + 1)
        digits = whole + frac
        fracLen = frac.size()
    }
    def shift = exp - fracLen
    if (shift < 0) {
        def drop = -shift
        def suffix = '0' * drop
        if (!digits.endsWith(suffix)) {
            return null
        }
        digits = digits.replaceFirst('0{' + drop + '}$', '')
        if (digits.isEmpty()) {
            digits = '0'
        }
    } else if (shift > 0) {
        digits = digits + ('0' * shift)
    }
    return digits.matches('[0-9]+') ? digits : null
}

def deleteOldCiComments() {
    def ctx = giteePrContext()
    if (!ctx) return
    try {
        withCredentials([string(credentialsId: 'gitee-token-secret', variable: 'GITEE_TOKEN')]) {
            // -G: --data-urlencode must be query params (GET list), same as draft query.
            // curl + readJSON: works on bare agents and in the builder image.
            def raw = sh(label: 'Fetch Gitee PR comments', script: """#!/bin/bash
set -uo pipefail
curl -sS -G --fail --max-time 15 \
  'https://gitee.com/api/v5/repos/${ctx.namespace}/${ctx.repo}/pulls/${ctx.pr}/comments?page=1&per_page=100' \
  --data-urlencode "access_token=\${GITEE_TOKEN}"
""", returnStdout: true).trim()
            if (!raw) {
                echo 'deleteOldCiComments: empty comment list response'
                return
            }
            writeFile file: '.ci-pr-comments.json', text: raw
            def data = readJSON file: '.ci-pr-comments.json'
            if (!(data instanceof List)) {
                echo "deleteOldCiComments: expected JSON array, got ${data?.getClass()?.name ?: 'null'}"
                return
            }
            def ids = []
            data.each { c ->
                if (!(c instanceof Map)) {
                    return
                }
                def body = (c.body ?: '').toString()
                def ctype = (c.comment_type ?: '').toString()
                if (ctype != 'pr_comment' || !body.contains('<!-- x-kernel-ci -->')) {
                    return
                }
                def commentId = giteeCommentIdString(c.id)
                if (commentId) {
                    ids << commentId
                } else {
                    echo "deleteOldCiComments: skip comment with non-integral id (${c.id})"
                }
            }
            ids.each { commentId ->
                def code = sh(label: 'Delete old Gitee CI comment', script: """#!/bin/bash
set -uo pipefail
resp=\$(curl -sS -w '\\n%{http_code}' --max-time 10 -X DELETE \
  'https://gitee.com/api/v5/repos/${ctx.namespace}/${ctx.repo}/pulls/comments/${commentId}' \
  --data-urlencode "access_token=\${GITEE_TOKEN}" 2>&1) || true
code=\$(echo "\$resp" | tail -1)
echo "\$code"
""", returnStdout: true).trim()
                if (code ==~ /^2[0-9][0-9]$/) {
                    echo "Deleted old CI comment #${commentId} (HTTP ${code})"
                } else {
                    echo "Failed to delete CI comment #${commentId} (HTTP ${code ?: 'unknown'})"
                }
            }
        }
    } catch (e) {
        propagateCiTermination(e)
        echo "deleteOldCiComments skipped: ${e.message}"
    }
}

def notifyGiteePullRequest(String message) {
    if (env.giteePullRequestIid?.trim()) {
        addGiteeMRComment comment: message
    } else {
        echo 'Skipping Gitee PR comment because this is not a PR build'
    }
}

// ==========================================================================
// Section 9: stage logs, build comment and finalize
// ==========================================================================

/**
 * sh step for stage bodies: prepends the shebang, strict mode and the stage-log
 * tee line to the caller's script. Blocks that manage those parts themselves
 * (set +e, returnStdout/returnStatus, or no stage log) keep calling sh directly.
 */
def ciSh(String stageName, String label, String script) {
    sh label: label, script: """#!/bin/bash
set -euo pipefail
${stageLogTeeLine(stageName)}
${script.trim()}
"""
}

def stageLogAnsiFilterPipe() {
    return "sed -u -e 's/\\x1[Bb]\\[[0-9;]*[a-zA-Z]//g' -e 's/\\x9[Bb]\\[[0-9;]*[a-zA-Z]//g' -e 's/\\[[0-9;]*[mK]//g'"
}

def stageLogFile(String stageName) {
    return "${ciStageLogRoot()}/${sanitizeStageFileName(stageName)}.log"
}

def initStageLog(String stageName) {
    if (!env.ROOT_WS?.trim()) {
        return
    }
    def logFile = stageLogFile(stageName)
    withEnv([
        "_CI_STAGE_LOG_DIR=${ciStageLogRoot()}",
        "_CI_STAGE_LOG_FILE=${logFile}",
    ]) {
        sh label: "Prepare stage log: ${stageName}", script: '''#!/bin/bash
set -euo pipefail
install -d -m 0755 "${_CI_STAGE_LOG_DIR}"
: >"${_CI_STAGE_LOG_FILE}"
chmod 0644 "${_CI_STAGE_LOG_FILE}"
'''
    }
}

def stageLogTeeLine(String stageName) {
    def logFile = stageLogFile(stageName)
    def filter = stageLogAnsiFilterPipe()
    return "exec > >(${filter} | tee -a '${logFile}') 2>&1"
}

def readStageLogFile(String path) {
    if (!path?.trim() || !fileExists(path)) {
        return ''
    }
    try {
        return readFile(path).trim()
    } catch (e) {
        echo "read stage log ${path} failed: ${e.message}"
        return ''
    }
}

def sanitizeStageLogForDisplay(String text) {
    if (!text?.trim()) {
        return ''
    }
    def cleaned = text
        .replaceAll(/\u001B\[[0-9;?]*[ -\/]*[@-~]/, '')
        .replaceAll(/\u009B[0-9;?]*[ -\/]*[@-~]/, '')
        .replaceAll(/\[(?:\d{1,3};?)*[mK]/, '')
        .replaceAll(/\r/, '')
        .replaceAll(/\n{4,}/, '\n\n\n')
    return cleaned.trim()
}

/** PR 评论与 Gitee 侧约定：长阶段日志取尾部片段，便于看到 rootfs 等后段失败。 */
def truncateLogForDisplay(String text, int maxChars = 4000) {
    def trimmed = text?.trim() ?: ''
    if (trimmed.length() <= maxChars) {
        return trimmed
    }
    return trimmed.substring(trimmed.length() - maxChars)
}

def resolveFailedStageLog(String stageName, Map ciResults) {
    def stageLog = readStageLogFile(stageLogFile(stageName))
    if (stageLog) {
        return sanitizeStageLogForDisplay(stageLog)
    }
    return sanitizeStageLogForDisplay(ciResults[stageName]?.detail?.trim() ?: '')
}

def archiveFailedStageLogs(Map ciResults) {
    try {
        def failedLogs = [:]
        def failedStages = ciStageOrder().findAll { ciResults[it]?.status == 'failed' }
        if (failedStages.isEmpty()) {
            return failedLogs
        }

        withEnv(["_CI_STAGE_LOG_DIR=${ciStageLogRoot()}"]) {
            sh label: 'Prepare failed stage log archive', script: '''
mkdir -p "${_CI_STAGE_LOG_DIR}" || true
'''
        }

        failedStages.each { stageName ->
            def logContent = resolveFailedStageLog(stageName, ciResults)
            if (!logContent) {
                echo "No log captured for failed stage: ${stageName}"
                return
            }
            failedLogs[stageName] = logContent
        }
        return failedLogs
    } catch (e) {
        echo "archiveFailedStageLogs failed: ${e.message}"
        return [:]
    }
}

def archiveArtifactPatterns() {
    // Success with no meta issues: keep only the PR/summary comment.
    // Failed stages, timeout/abort, or Gitee post-meta issues keep diagnostic
    // logs. Do not call unstable() before this — giteeTestShouldPass still
    // needs SUCCESS at archive time. Coverage/docs only when toggles are on.
    // Code facts are archived on every outcome: their status.json tells
    // xreview whether they are ready, partial or failed, and why.
    def patterns = ['ci-summary.md', "${factsArtifactRoot()}/**/*"]
    def failedStages = ciStageOrder().findAll { ciResults[it]?.status == 'failed' }
    def buildUnsuccessful = !(currentBuild.currentResult in [null, 'SUCCESS'])
    def hasMetaIssues = !ciMetaIssues.isEmpty()
    def needsDiagnostics = failedStages || buildUnsuccessful || hasMetaIssues
    if (needsDiagnostics) {
        if (failedStages) {
            failedStages.each { name ->
                patterns << ".ci/stage-logs/${sanitizeStageFileName(name)}.log"
            }
        } else {
            // Timeout/abort/incomplete/meta-only: no status=='failed' stages.
            patterns << '.ci/stage-logs/**/*.log'
        }
        patterns.addAll([
            '.ci/work/**/artifacts/**/*',
            '.ci/work/**/logs/**/*',
            '.ci/work/**/unittest-output.log',
            '.ci/work/**/tee-test-output.log',
        ])
    }
    if (coverageEnabled()) {
        patterns << 'artifacts/coverage/**/*'
    }
    if (docCheckEnabled()) {
        patterns << 'artifacts/docs/**/*'
    }
    return patterns
}

def buildShortBuildDescription(Map results) {
    def pr = env.giteePullRequestIid?.trim() ? "PR#${env.giteePullRequestIid}" : 'manual'
    def sha = resolveHeadSha()?.take(8) ?: env.GIT_COMMIT?.take(8) ?: ''
    def failedStages = ciStageOrder().findAll { results[it]?.status == 'failed' }
    if (currentBuild.currentResult == 'SUCCESS' && failedStages.isEmpty() && ciMetaIssues.isEmpty()) {
        return "${pr} ✅ ${sha}".trim()
    }
    if (env.giteePullRequestIid?.trim() && failedStages.isEmpty() && !ciMetaIssues.isEmpty()) {
        return "${pr} ⚠️ post-meta ${sha}".trim()
    }
    if (!failedStages.isEmpty()) {
        def failed = failedStages.take(2).join(', ')
        def suffix = failedStages.size() > 2 ? " +${failedStages.size() - 2}" : ''
        return "${pr} ❌ ${failed}${suffix} ${sha}".trim()
    }
    return "${pr} ❌ ${currentBuild.currentResult} ${sha}".trim()
}

def finalizeCiBuild() {
    restoreReplayGiteeEnv()

    if (env.giteePullRequestIid?.trim()) {
        def scriptPath = resolveGiteeCheckRunsScript()
        if (!scriptPath) {
            recordCiMetaIssue(giteeFinalizeScriptMissingMessage())
        }
    }

    def failedStageLogs = archiveFailedStageLogs(ciResults)
    def coverageSummary = collectCoverageSummary()
    def built = buildCombinedComment(ciResults, coverageSummary, failedStageLogs, ciMetaIssues)
    writeFile file: 'ci-summary.md', text: built.comment.replaceFirst(/^<!-- x-kernel-ci -->\n/, '')
    currentBuild.description = buildShortBuildDescription(ciResults)
    archiveArtifacts artifacts: archiveArtifactPatterns().join(','), allowEmptyArchive: true

    deleteOldCiComments()
    notifyGiteePullRequest(built.comment)

    giteeFinalizeAllCheckRuns(ciResults, failedStageLogs)
    giteeRefreshFailedCheckOutputs(ciResults, failedStageLogs)
    giteeReorderSequentialCheckRuns(ciResults, failedStageLogs)

    // Gitee「测试通过」只看阶段结果；Post 元数据异常仍用 unstable() 标 Jenkins，但不撤销 PR test pass。
    def giteeTestShouldPass = currentBuild.currentResult == 'SUCCESS' &&
        ciStageOrder().every { ciResults[it]?.status == 'passed' }
    applyDeferredCiMetaUnstable()

    if (giteeTestShouldPass) {
        giteeTestPass()
    } else {
        giteeTestReset()
    }

}

def buildCombinedComment(Map ciResults, String coverageSummary, Map failedStageLogs = [:], List ciMetaIssues = []) {
    def result = buildCiComment(ciResults, coverageSummary, failedStageLogs, ciMetaIssues)
    return [
        comment: "<!-- x-kernel-ci -->\n${result.body}",
        allPassed: result.allPassed,
    ]
}

def buildCiComment(Map results, String coverageSummary = '', Map failedStageLogs = [:], List ciMetaIssues = []) {
    def stagesUrl = "${env.BUILD_URL}stages/"
    def stageOrder = ciStageOrder()
    def normalizedResults = [:]
    stageOrder.each { name ->
        normalizedResults[name] = results[name] ?: [
            status: 'not_run',
            detail: '该阶段未执行，通常是前序阶段失败导致。请查看 Jenkins Stages 详情。'
        ]
    }
    def stagesAllPassed = stageOrder.every { normalizedResults[it].status == 'passed' }
    def metaOnly = currentBuild.currentResult == 'SUCCESS' && stagesAllPassed && !ciMetaIssues.isEmpty()
    def allPassed = currentBuild.currentResult == 'SUCCESS' && stagesAllPassed && ciMetaIssues.isEmpty()
    def header
    if (allPassed) {
        header = '## ✅ Jenkins CI 构建成功'
    } else if (metaOnly) {
        header = '## ⚠️ Jenkins CI：阶段已通过，Post / Gitee 元数据异常'
    } else {
        header = '## ❌ Jenkins CI 构建失败'
    }

    def rows = stageOrder.collect { name ->
        def r = normalizedResults[name]
        def icon = r.status == 'passed' ? '✅' : (r.status in ['not_run', 'skipped'] ? '⏭' : '❌')
        "| ${name} | ${icon} |"
    }.join('\n')

    def table = """\
${header}

| 阶段 | 状态 |
|------|------|
${rows}

 [查看详细日志 (Jenkins Stages)](${stagesUrl})
- Job: `${env.JOB_NAME}`  Build: `#${env.BUILD_NUMBER}`"""

    def baseUrl = "${env.BUILD_URL}artifact"
    def coverageBlock = ''
    if (coverageSummary?.trim()) {
        def links = ['x86_64', 'aarch64'].collect { arch ->
            "[${arch} HTML 报告](${baseUrl}/artifacts/coverage/${arch}/coverage-html/index.html)"
        }.join(' | ')
        coverageBlock = "\n### 📊 代码覆盖率\n\n${coverageSummary}\n\n${links}\n"
    }

    def docBlock = ''
    if (allPassed && docCheckEnabled()) {
        docBlock = "\n### 📚 Rust 文档\n\n[aarch64 API 文档](${baseUrl}/artifacts/docs/aarch64/doc/index.html)\n"
    }

    def metaBlock = ''
    if (ciMetaIssues) {
        def bullets = ciMetaIssues.collect { issue -> "- ${issue}" }.join('\n')
        metaBlock = "\n### ⚠️ Post / Gitee 元数据\n\n${bullets}\n"
    }

    def errorBlocks = stageOrder.findAll { name ->
        normalizedResults[name].status == 'failed'
    }.collect { name ->
        def caseLinks = formatRuntimeFailedCasesMarkdown(name)
        def detail = truncateLogForDisplay(
            failedStageLogs[name]?.trim() ?: normalizedResults[name].detail ?: '')
        def body
        if (caseLinks) {
            body = caseLinks
            if (detail) {
                body += "\n\n<details>\n<summary>查看阶段日志片段</summary>\n\n" +
                    '```' + "\n${detail}\n" + '```' + "\n</details>"
            }
        } else if (detail) {
            body = "<details>\n<summary>查看错误详情</summary>\n\n" +
                '```' + "\n${detail}\n" + '```' + "\n</details>"
        } else {
            body = normalizedResults[name].detail ?: '请查看 Jenkins Stages 详情。'
        }
        "\n### ❌ ${name}\n\n${body}"
    }.join('\n')

    def details = metaBlock + coverageBlock + docBlock + (errorBlocks ? "${errorBlocks}\n" : '')
    def body = table + details
    if (!allPassed || metaOnly) {
        body = table + "\n\n<details>\n<summary>查看构建详情</summary>\n\n" + details + "\n</details>"
    }
    return [body: body, allPassed: allPassed]
}
