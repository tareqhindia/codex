#requires -Version 7.0
[CmdletBinding()]
param(
    [Parameter(Mandatory)][ValidateSet('Prepare','Lint','Test','Build','Finish','Sample','TestCapacity','ReleaseCapacity','CacheKey','CacheSize','Schema')][string]$Phase,
    [string]$Receipts,
    [string]$BuildRoot,
    [ValidateSet('Clippy','Test','Release')][string]$CacheStage = 'Test'
)
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true
$repo = (Resolve-Path (Join-Path $PSScriptRoot '../..')).Path
$baseline = '68bee04c62461278e97c4b88a9b04770aaa8539b'
$tree = '7ce127ab04842e6d05b0e89dbf9b7b2f4367fd01'
$target = 'x86_64-pc-windows-msvc'

if ($env:GITHUB_ACTIONS -ne 'true' -or $env:GITHUB_REPOSITORY -ne 'tareqhindia/codex' -or
    $env:GITHUB_REF -notmatch '^refs/heads/rescue/desktop-approved-v') {
    throw 'The approved rescue branch and GitHub-hosted workflow are required.'
}

function Write-Receipt([string]$Path, $Value) {
    $Value | ConvertTo-Json -Depth 12 | Set-Content -LiteralPath $Path -Encoding utf8
}

function Get-CacheBytes([string[]]$Directories) {
    $bytes = 0L
    foreach ($directory in $Directories) {
        if (Test-Path -LiteralPath $directory -PathType Container) {
            $items = Get-ChildItem -LiteralPath $directory -File -Recurse -Force
            $bytes += [long](($items | Measure-Object Length -Sum).Sum)
        }
    }
    return $bytes
}

# Run27 recorded a 3.686 GiB validation peak and a 6.009 GiB Release peak
# across rustc, Cargo and the observed link processes. Add margin per worker.
function Get-WorkerBudget([string]$Lane, [int]$Cpu, [long]$Physical, [long]$Commit) {
    $slot = switch ($Lane) {
        Validation { 4.5GB }
        TestRun { 2.5GB }
        Release { 7GB }
        default { throw "Unknown workload $Lane." }
    }
    $physicalSlots = [Math]::Floor(($Physical - 2GB) / $slot)
    $commitSlots = [Math]::Floor(($Commit - 3GB) / $slot)
    return [int][Math]::Max(0, [Math]::Min($Cpu, [Math]::Min($physicalSlots, $commitSlots)))
}

function Get-CommitHeadroom($Os) {
    $counters = Get-CimInstance Win32_PerfFormattedData_PerfOS_Memory -ErrorAction SilentlyContinue
    if ($counters -and $counters.CommitLimit -gt 0) {
        return [long]$counters.CommitLimit - [long]$counters.CommittedBytes
    }
    return [long]$Os.FreeVirtualMemory * 1024
}

function Assert-VolumeRoom([string]$Path, [long]$Minimum) {
    $drive = [IO.DriveInfo]::new([IO.Path]::GetPathRoot($Path))
    if ($drive.AvailableFreeSpace -lt $Minimum) {
        $minimumGiB = $Minimum / 1GB
        throw "The hosted volume $($drive.Name) requires $minimumGiB GiB free."
    }
}

function Measure-Workers([string]$Lane) {
    $os = Get-CimInstance Win32_OperatingSystem
    $available = [long]$os.FreePhysicalMemory * 1024
    $commit = Get-CommitHeadroom $os
    $cores = [Environment]::ProcessorCount
    $workers = Get-WorkerBudget $Lane $cores $available $commit
    @{
        utc = [DateTime]::UtcNow.ToString('o')
        lane = $Lane
        availableBytes = $available
        commitHeadroomBytes = $commit
        logicalCpus = $cores
        selectedWorkers = $workers
    } | ConvertTo-Json -Compress | Add-Content -LiteralPath (Join-Path $env:RESCUE_DESKTOP_RECEIPTS 'parallelism.jsonl') -Encoding utf8
    if ($workers -lt 1) { throw "Insufficient measured RAM or commit headroom for $Lane." }
    Write-Host "$Lane workers on this runner: $workers"
    return $workers
}

function Assert-CleanTree {
    if ((git -C $repo rev-parse HEAD) -cne $env:GITHUB_SHA) { throw 'Unexpected candidate revision.' }
    $status = @(git -C $repo status --porcelain)
    if ($env:RESCUE_DESKTOP_RECEIPTS -and (Test-Path -LiteralPath $env:RESCUE_DESKTOP_RECEIPTS -PathType Container)) {
        Write-Receipt (Join-Path $env:RESCUE_DESKTOP_RECEIPTS "source-state-$Phase.json") @{
            source = $env:GITHUB_SHA
            phase = $Phase
            status = $status
        }
        if ($status.Count -gt 0) {
            git -C $repo diff --no-ext-diff --binary HEAD |
                Set-Content -LiteralPath (Join-Path $env:RESCUE_DESKTOP_RECEIPTS "source-diff-$Phase.patch") -Encoding utf8
        }
    }
    if ($status.Count -gt 0) { throw "Unexpected change to the source tree: $($status -join '; ')" }
}

function Assert-WindowsX64Binary([string]$Path) {
    $reader = [IO.BinaryReader]::new([IO.File]::OpenRead($Path))
    try {
        if ($reader.BaseStream.Length -lt 64 -or $reader.ReadUInt16() -ne 0x5a4d) {
            throw "Missing DOS executable header in $Path."
        }
        $reader.BaseStream.Position = 0x3c
        $header = $reader.ReadUInt32()
        if ($header -gt ($reader.BaseStream.Length - 24)) {
            throw "Invalid PE header offset in $Path."
        }
        $reader.BaseStream.Position = $header
        if ($reader.ReadUInt32() -ne 0x4550 -or $reader.ReadUInt16() -ne 0x8664) {
            throw "Expected an x64 PE header in $Path."
        }
    } finally {
        $reader.Dispose()
    }
}

if ($Phase -eq 'Sample') {
    try {
        while (-not (Test-Path -LiteralPath (Join-Path $Receipts 'stop-sampling'))) {
            $os = Get-CimInstance Win32_OperatingSystem
            $drive = [IO.DriveInfo]::new([IO.Path]::GetPathRoot($BuildRoot))
            $compilers = @(Get-Process rustc,cargo,link,lld-link,rust-lld -ErrorAction SilentlyContinue |
                Select-Object ProcessName,WorkingSet64)
            @{
                utc = [DateTime]::UtcNow.ToString('o')
                freeRamBytes = [int64]$os.FreePhysicalMemory * 1024
                commitHeadroomBytes = (Get-CommitHeadroom $os)
                freeDiskBytes = $drive.AvailableFreeSpace
                compilers = $compilers
            } | ConvertTo-Json -Depth 4 -Compress | Add-Content -LiteralPath (Join-Path $Receipts 'resources.jsonl') -Encoding utf8
            Start-Sleep -Seconds 15
        }
    } catch {
        [IO.File]::WriteAllText((Join-Path $Receipts 'sampler-error'), $_.Exception.Message)
        throw
    } finally {
        [IO.File]::WriteAllText((Join-Path $Receipts 'sampler-exited'), '')
    }
    return
}

if ($Phase -eq 'Finish') {
    if ($env:RESCUE_DESKTOP_RECEIPTS -and (Test-Path -LiteralPath $env:RESCUE_DESKTOP_RECEIPTS)) {
        [IO.File]::WriteAllText((Join-Path $env:RESCUE_DESKTOP_RECEIPTS 'stop-sampling'), '')
        $exited = Join-Path $env:RESCUE_DESKTOP_RECEIPTS 'sampler-exited'
        $timer = [Diagnostics.Stopwatch]::StartNew()
        while (-not (Test-Path -LiteralPath $exited) -and $timer.Elapsed.TotalSeconds -lt 20) {
            Start-Sleep -Milliseconds 250
        }
        $sampleLog = Join-Path $env:RESCUE_DESKTOP_RECEIPTS 'resources.jsonl'
        if (-not (Test-Path -LiteralPath $exited -PathType Leaf) -or
            (Test-Path -LiteralPath (Join-Path $env:RESCUE_DESKTOP_RECEIPTS 'sampler-error')) -or
            -not (Test-Path -LiteralPath $sampleLog -PathType Leaf) -or
            (Get-Item -LiteralPath $sampleLog).Length -eq 0) {
            throw 'The resource sampler did not finish with usable telemetry.'
        }
    }
    return
}

if ($Phase -eq 'Prepare') {
    Assert-CleanTree
    git -C $repo merge-base --is-ancestor $baseline HEAD
    if ((git -C $repo rev-parse "$baseline^{tree}") -cne $tree) { throw 'Official tree pin differs.' }
    git -C $repo diff --check $baseline HEAD
    $volume = Get-PSDrive -PSProvider FileSystem | Sort-Object Free -Descending | Select-Object -First 1
    # Run27 used 38.6 GiB including cache staging on the hosted runner.
    Assert-VolumeRoom $volume.Root 50GB
    Assert-VolumeRoom $env:RUNNER_TEMP 8GB
    $cargoPath = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $env:USERPROFILE '.cargo' }
    Assert-VolumeRoom $cargoPath 8GB
    # Stable absolute paths matter for Cargo freshness across runs on identical fresh images.
    $root = Join-Path $volume.Root 'cx-desktop'
    $receipts = Join-Path $env:RUNNER_TEMP 'desktop-compat-receipts'
    $bundle = Join-Path $env:RUNNER_TEMP 'desktop-compat-candidate'
    $scratch = Join-Path $root 'tmp'
    $targetDirectory = Join-Path $root 't'
    if ((Test-Path $root) -or (Test-Path $receipts) -or (Test-Path $bundle)) {
        throw 'Expected fresh runner output paths.'
    }
    New-Item -ItemType Directory -Path $root,$receipts,$bundle | Out-Null
    New-Item -ItemType Directory -Path $scratch,$targetDirectory | Out-Null
    @(
        "RESCUE_DESKTOP_RECEIPTS=$receipts"
        "RESCUE_DESKTOP_BUNDLE=$bundle"
        "CARGO_TARGET_DIR=$targetDirectory"
        "RESCUE_CARGO_CACHE_HOME=$cargoPath"
        "STABLE_GIT_COMMIT=$($env:GITHUB_SHA)"
        "TEMP=$scratch"
        "TMP=$scratch"
    ) | Add-Content -LiteralPath $env:GITHUB_ENV -Encoding utf8
    Write-Receipt (Join-Path $receipts 'source.json') @{
        source = $env:GITHUB_SHA
        officialBaseline = $baseline
        officialTree = $tree
        desktopPackage = '26.1209.2770.0'
        compilerJobs = 'Measured per workload'
        nativeNextestGroups = 'default'
        releaseLane = $true
        releaseCondition = 'all_required_gates_pass_in_this_run'
    }
    $arguments = @('-NoProfile','-File',('"' + $PSCommandPath + '"'),'Sample',
        '-Receipts',('"' + $receipts + '"'),'-BuildRoot',('"' + $root + '"'))
    Start-Process pwsh -ArgumentList $arguments -WindowStyle Hidden | Out-Null
    return
}

$receipts = $env:RESCUE_DESKTOP_RECEIPTS
if (-not (Test-Path -LiteralPath $receipts -PathType Container)) { throw 'Runner preflight is required.' }
Push-Location (Join-Path $repo 'codex-rs')
try {
    if ($Phase -eq 'TestCapacity') {
        Assert-VolumeRoom $env:CARGO_TARGET_DIR 28GB
        return
    }
    if ($Phase -eq 'ReleaseCapacity') {
        Assert-VolumeRoom $env:CARGO_TARGET_DIR 20GB
        return
    }
    if ($Phase -eq 'CacheKey') {
        $link = $env:CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_LINKER
        if (-not (Test-Path -LiteralPath $link -PathType Leaf)) {
            throw 'The MSVC setup step did not provide a resolvable Cargo linker.'
        }
        $cl = (Get-Command cl.exe -CommandType Application).Source
        $parts = [ordered]@{
            baseline = $baseline
            lock = (Get-FileHash -LiteralPath 'Cargo.lock').Hash
            toolchain = (rustc -Vv) -join [Environment]::NewLine
            cargo = cargo --version
            clippy = cargo clippy --version
            cargoConfig = git -C $repo rev-parse HEAD:codex-rs/.cargo/config.toml
            linker = (Get-FileHash -LiteralPath $link).Hash
            cCompiler = (Get-FileHash -LiteralPath $cl).Hash
            windowsSdkVersion = $env:WindowsSDKVersion
            v8ManifestTree = git -C $repo rev-parse HEAD:third_party/v8
            sqliteFlags = $env:LIBSQLITE3_FLAGS
            target = $target
            profiles = 'debug and release'
            imageOS = $env:ImageOS
            imageVersion = $env:ImageVersion
            targetDirectory = $env:CARGO_TARGET_DIR
            workspace = $repo
            rustFlags = $env:RUSTFLAGS
            encodedRustFlags = $env:CARGO_ENCODED_RUSTFLAGS
            devDebug = $env:CARGO_PROFILE_DEV_DEBUG
            testDebug = $env:CARGO_PROFILE_TEST_DEBUG
            devSplitDebug = $env:CARGO_PROFILE_DEV_SPLIT_DEBUGINFO
            testSplitDebug = $env:CARGO_PROFILE_TEST_SPLIT_DEBUGINFO
            incremental = $env:CARGO_INCREMENTAL
            buildScript = (Get-FileHash -LiteralPath $PSCommandPath).Hash
        }
        $bytes = [Text.Encoding]::UTF8.GetBytes(($parts | ConvertTo-Json -Compress))
        $digest = [Convert]::ToHexString([Security.Cryptography.SHA256]::HashData($bytes)).ToLowerInvariant()
        "key=rescue-desktop-compiled-v2-$digest" >> $env:GITHUB_OUTPUT
        [void]$parts.Remove('encodedRustFlags')
        [void]$parts.Remove('rustFlags')
        Write-Receipt (Join-Path $receipts 'compiled-cache-identity.json') @{
            source = $env:GITHUB_SHA
            compatibilitySha256 = $digest
            inputs = $parts
        }
        return
    }
    if ($Phase -eq 'CacheSize') {
        $profile = if ($CacheStage -eq 'Release') { 'release' } else { 'debug' }
        $cap = if ($CacheStage -eq 'Clippy') { 3GB } else { 4GB }
        $paths = foreach ($layout in @("$target/$profile", $profile)) {
            foreach ($directory in @('.fingerprint','build','deps')) {
                Join-Path $env:CARGO_TARGET_DIR "$layout/$directory"
            }
        }
        $bytes = Get-CacheBytes $paths
        $save = if ($bytes -gt 0 -and $bytes -le $cap) { 'yes' } else { 'no' }
        "compiled=$save" >> $env:GITHUB_OUTPUT
        $sizes = @{ compiled = @{ bytes = $bytes; capBytes = $cap; save = $save } }
        if ($CacheStage -eq 'Clippy') {
            $dependencyPaths = @('registry/cache', 'registry/index') | ForEach-Object {
                Join-Path $env:RESCUE_CARGO_CACHE_HOME $_
            }
            $dependencyBytes = Get-CacheBytes $dependencyPaths
            $dependencyCap = 2GB
            $dependencySave = if ($dependencyBytes -gt 0 -and $dependencyBytes -le $dependencyCap) { 'yes' } else { 'no' }
            "dependencies=$dependencySave" >> $env:GITHUB_OUTPUT
            $components = [ordered]@{}
            foreach ($component in @('registry/cache', 'registry/index', 'git/db')) {
                $components[$component] = Get-CacheBytes @((Join-Path $env:RESCUE_CARGO_CACHE_HOME $component))
            }
            $sizes.dependencies = @{
                bytes = $dependencyBytes
                capBytes = $dependencyCap
                save = $dependencySave
                selected = @('registry/cache', 'registry/index')
                excluded = @('git/db')
                componentBytes = $components
            }
        }
        Write-Receipt (Join-Path $receipts "compiled-cache-sizes-$CacheStage.json") $sizes
        return
    }
    $testPackages = @('codex-cli','codex-app-server','codex-app-server-protocol',
        'codex-core','codex-config','codex-api','codex-model-provider',
        'codex-model-provider-info','codex-models-manager','codex-login','codex-history')
    $packages = @($testPackages | ForEach-Object { '-p'; $_ })
    if ($Phase -eq 'Lint') {
        Assert-VolumeRoom $env:CARGO_TARGET_DIR 28GB
        $compileWorkers = Measure-Workers Validation
        $lintPackages = $packages + @('-p','codex-tui')
        try {
            cargo clippy --locked --keep-going -j $compileWorkers --all-targets --no-deps @lintPackages -- -D warnings *>&1 |
                Tee-Object -FilePath (Join-Path $receipts 'clippy.log')
        } catch [System.Management.Automation.NativeCommandExitException] {
            $requiredLintFailure = $_
            # Smaller graphs can reach targets that the combined feature graph blocked.
            $lanes = [ordered]@{
                dependencies = @($testPackages | Where-Object { $_ -notin @('codex-cli','codex-app-server','codex-core') })
                core = @('codex-core')
                appServer = @('codex-app-server')
                tui = @('codex-tui')
                cli = @('codex-cli')
            }
            foreach ($lane in $lanes.GetEnumerator()) {
                $lanePackages = @($lane.Value | ForEach-Object { '-p'; $_ })
                try {
                    $compileWorkers = Measure-Workers Validation
                    cargo clippy --locked --keep-going -j $compileWorkers --all-targets --no-deps @lanePackages -- -D warnings *>&1 |
                        Tee-Object -FilePath (Join-Path $receipts "clippy-$($lane.Key).log")
                } catch [System.Management.Automation.NativeCommandExitException] {
                    Write-Host "Independent Clippy scope $($lane.Key) failed with exit code $($_.Exception.ExitCode)."
                }
            }
            throw $requiredLintFailure
        }
        return
    }
    if ($Phase -eq 'Schema') {
        Assert-VolumeRoom $env:CARGO_TARGET_DIR 28GB
        $compileWorkers = Measure-Workers Validation
        Assert-CleanTree
        $generatedSchema = Join-Path $receipts 'config-schema.generated.json'
        cargo run --locked -j $compileWorkers -p codex-config-schema --bin codex-write-config-schema -- --out $generatedSchema *>&1 |
            Tee-Object -FilePath (Join-Path $receipts 'config-schema.log')
        try {
            py -3.12 -I -B (Join-Path $PSScriptRoot 'check-config-schema.py') --repo $repo --generated $generatedSchema --receipts $receipts
        } finally {
            Assert-CleanTree
        }
        return
    }
    if ($Phase -eq 'Test') {
        Assert-VolumeRoom $env:CARGO_TARGET_DIR 28GB
        $compileWorkers = Measure-Workers Validation
        $gates = @(
            'print_startup_config'
            'startup_config_'
            'startup_gateway_oauth_cancels_pending_browser_login'
            'suite::v2::workspace_routing::'
            'suite::v2::account::enterprise_tests::'
            'suite::v2::account::workspace_switching::'
            'suite::v2::config_requirements_login::'
            'suite::v2::config_requirements_application::'
            'suite::v2::config_requirements_desktop::'
            'suite::v2::config_model_provider_requirements::'
            'suite::v2::config_server::'
            'suite::v2::initialize::'
            'suite::v2::model_list::'
            'suite::v2::model_list_requirements_tests::'
            'schema_fixture'
            'config_schema_matches_fixture'
            'experimental_precomputed_exports_match_generated'
            'provider_selection'
            'provider_selection_external_'
            'suite::agent_websocket::pending_host_tier_settings_reply_does_not_block_interrupt'
            'turn_guard'
            'external_model'
            'compact'
            'resume'
            'retry'
            'portability'
            'reconnect'
            'provider_context_percent_'
            'auth_env_telemetry'
            'thread_settings_update'
            'suite::v2::thread_revert::'
            'request_processors::thread_lifecycle::listener_shutdown_tests::revert_settles_interrupts_before_replacing_a_runtime'
            'suite::v2::guardian_v2::history::'
            'stream_error_allows_next_turn'
            'stream_no_completed'
            'response_item_rollout_line_preserves_shape'
            'response_item_envelope_ignores_unknown_harness_metadata_fields'
            'response_item_replacement_history_accepts_legacy_shape'
        )
        $filter = ($gates | ForEach-Object { "test($_)" }) -join ' | '
        $listPath = Join-Path $receipts 'selected-tests.json'
        try {
            cargo nextest list --locked --build-jobs $compileWorkers @packages -E $filter --message-format json |
                Set-Content -LiteralPath $listPath -Encoding utf8
        } catch [System.Management.Automation.NativeCommandExitException] {
            $discoveryFailure = $_
            $compileWorkers = Measure-Workers Validation
            try {
                cargo build --locked --tests --keep-going -j $compileWorkers @packages *>&1 |
                    Tee-Object -FilePath (Join-Path $receipts 'test-compile-diagnostics.log')
            } catch [System.Management.Automation.NativeCommandExitException] {
                Write-Host "Independent test compilation failed with exit code $($_.Exception.ExitCode)."
            }
            throw $discoveryFailure
        }
        $selected = Get-Content -LiteralPath $listPath -Raw | ConvertFrom-Json -AsHashtable
        $names = @($selected['rust-suites'].Values | ForEach-Object {
            $_.testcases.GetEnumerator() | Where-Object { $_.Value.'filter-match'.status -eq 'matches' } |
                ForEach-Object Key
        })
        foreach ($gate in $gates) {
            if (-not ($names | Select-String -SimpleMatch $gate -Quiet)) {
                throw "No matching test for $gate."
            }
        }
        $transactionTests = @(
            'suite::v2::thread_settings_update::provider_selection_integration::provider_selection_turn_commits_with_native_settings'
            'suite::v2::thread_settings_update::provider_selection_integration::provider_selection_native_rejection_keeps_cold_route'
            'request_processors::thread_lifecycle::listener_shutdown_tests::provider_selection_rejected_after_registration::policy_permits_rollback'
            'request_processors::thread_lifecycle::listener_shutdown_tests::provider_selection_rejected_after_registration::policy_denies_rollback'
            'request_processors::thread_lifecycle::listener_shutdown_tests::provider_selection_rejected_after_registration::owner_changes'
            'request_processors::thread_lifecycle::listener_shutdown_tests::provider_selection_rejected_after_registration::policy_changes_after_admission'
            'suite::turn_input_submission::provider_selection_idle_fence_keeps_the_admitted_turn'
            'suite::turn_input_submission::provider_selection_propagates_persistence_close_failure'
        )
        foreach ($name in $transactionTests) {
            if ($names -cnotcontains $name) {
                throw "Provider transaction acceptance case was not selected: $name."
            }
        }
        cargo build --locked -j $compileWorkers --target $target -p codex-code-mode-host --bin codex-code-mode-host
        Assert-WindowsX64Binary (Join-Path $env:CARGO_TARGET_DIR "$target/debug/codex-code-mode-host.exe")
        cargo build --locked -j $compileWorkers --target $target -p codex-rmcp-client --bin test_stdio_server
        $stdioServer = Join-Path $env:CARGO_TARGET_DIR "$target/debug/test_stdio_server.exe"
        Assert-WindowsX64Binary $stdioServer
        Write-Receipt (Join-Path $receipts 'stdio-test-helper.json') @{
            path = $stdioServer
            bytes = (Get-Item -LiteralPath $stdioServer).Length
            sha256 = (Get-FileHash -LiteralPath $stdioServer -Algorithm SHA256).Hash
        }
        $testWorkers = Measure-Workers TestRun
        try {
            cargo nextest run --locked --build-jobs $compileWorkers --test-threads $testWorkers --no-fail-fast --success-output immediate @packages -E $filter *>&1 |
                Tee-Object -FilePath (Join-Path $receipts 'nextest.log')
        } finally {
            $junit = Join-Path $env:CARGO_TARGET_DIR 'nextest/default/junit.xml'
            if (Test-Path -LiteralPath $junit -PathType Leaf) {
                Copy-Item -LiteralPath $junit -Destination (Join-Path $receipts 'nextest-junit.xml')
            }
        }
        if (Select-String -LiteralPath (Join-Path $receipts 'nextest.log') -SimpleMatch 'skipping cloud-managed subprocess' -Quiet) {
            throw 'A managed policy subprocess test skipped its required body.'
        }
        Assert-CleanTree
        return
    }

    if ($env:RESCUE_DESKTOP_CLIPPY_OUTCOME -cne 'success' -or
        $env:RESCUE_DESKTOP_SCHEMA_OUTCOME -cne 'success' -or
        $env:RESCUE_DESKTOP_TESTS_OUTCOME -cne 'success') {
        throw 'The Release build requires successful Clippy, Schema, and tests from this run.'
    }
    $binaries = @('codex','codex-app-server','codex-code-mode-host',
        'codex-command-runner','codex-windows-sandbox-setup','codex-windows-sandbox-service')
    $buildArgs = @()
    foreach ($binary in $binaries) { $buildArgs += @('--bin', $binary) }
    Assert-VolumeRoom $env:CARGO_TARGET_DIR 20GB
    if ($env:STABLE_GIT_COMMIT -cne $env:GITHUB_SHA) {
        throw 'The build stamp does not match the verified source.'
    }
    $releaseWorkers = Measure-Workers Release
    cargo build --locked -j $releaseWorkers --release --target $target --timings @buildArgs *>&1 |
        Tee-Object -FilePath (Join-Path $receipts 'release-build.log')
    Copy-Item -LiteralPath (Join-Path $env:CARGO_TARGET_DIR 'cargo-timings/cargo-timing.html') -Destination $receipts
    Assert-CleanTree
    $release = Join-Path $env:CARGO_TARGET_DIR "$target/release"
    $bundle = $env:RESCUE_DESKTOP_BUNDLE
    $identities = [ordered]@{}
    foreach ($binary in $binaries) {
        $name = "$binary.exe"
        $candidate = Join-Path $release $name
        Assert-WindowsX64Binary $candidate
        $identities[$name] = @{
            bytes = (Get-Item -LiteralPath $candidate).Length
            sha256 = (Get-FileHash -LiteralPath $candidate -Algorithm SHA256).Hash.ToLowerInvariant()
        }
    }
    Write-Receipt (Join-Path $receipts 'binaries.json') @{
        source = $env:GITHUB_SHA
        tree = git -C $repo rev-parse 'HEAD^{tree}'
        baseline = $baseline
        runId = $env:GITHUB_RUN_ID
        runAttempt = $env:GITHUB_RUN_ATTEMPT
        target = $target
        toolchain = (rustc -Vv) -join [Environment]::NewLine
        uiVersion = '26.1209.2770.0'
        runtimeVersion = '0.177.1'
        binaries = $identities
    }
    $smokeDirectory = Join-Path $env:TEMP 'desktop-native-smoke'
    try {
        py -3.12 -B (Join-Path $PSScriptRoot 'desktop-native-smoke.py') --codex (Join-Path $release 'codex.exe') --sha256 $identities['codex.exe'].sha256 --output-dir $smokeDirectory --desktop-client-version '26.1209.2770.0'
    } finally {
        $smokeReceipt = Join-Path $smokeDirectory 'receipt.json'
        if (Test-Path -LiteralPath $smokeReceipt -PathType Leaf) {
            Copy-Item -LiteralPath $smokeReceipt -Destination (Join-Path $receipts 'native-smoke.json')
        }
    }
    Assert-CleanTree
    foreach ($name in $identities.Keys) {
        $staged = Join-Path $bundle $name
        Copy-Item -LiteralPath (Join-Path $release $name) -Destination $staged
        $hash = (Get-FileHash -LiteralPath $staged -Algorithm SHA256).Hash.ToLowerInvariant()
        if ((Get-Item -LiteralPath $staged).Length -ne $identities[$name].bytes -or
            $hash -cne $identities[$name].sha256) {
            throw "Staged binary differs from the qualified build for $name."
        }
    }
    Copy-Item -LiteralPath (Join-Path $receipts 'binaries.json') -Destination (Join-Path $bundle 'candidate-manifest.json')
} finally {
    Pop-Location
}
