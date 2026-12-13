#requires -Version 7.0
[CmdletBinding()]
param(
    [Parameter(Mandatory)]
    [ValidateSet('Prepare', 'CacheKey', 'List', 'Run', 'MeasureCache')]
    [string]$Phase
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $false
$repo = (Resolve-Path (Join-Path $PSScriptRoot '../..')).Path
$target = 'x86_64-pc-windows-msvc'

$guardianTests = @(
    'suite::v2::guardian_v2::history::guardians_retain_evidence_after_compaction_and_resume::compatible_checkpoint'
    'suite::v2::guardian_v2::history::guardians_retain_evidence_after_compaction_and_resume::different_sync_hash_preserves_retained_evidence'
    'suite::v2::guardian_v2::history::guardians_retain_evidence_after_compaction_and_resume::disabled_luna_reuse_requires_sync'
    'suite::v2::guardian_v2::history::guardians_retain_evidence_after_compaction_and_resume::empty_luna_compatibility'
    'suite::v2::guardian_v2::history::guardians_retain_evidence_after_compaction_and_resume::empty_producer_preserves_retained_evidence'
    'suite::v2::guardian_v2::history::guardians_retain_evidence_after_compaction_and_resume::empty_sync_hash_preserves_retained_evidence'
    'suite::v2::guardian_v2::history::guardians_retain_evidence_after_compaction_and_resume::incompatible_checkpoint'
    'suite::v2::guardian_v2::history::guardians_retain_evidence_after_compaction_and_resume::source_call_evicted'
    'suite::v2::guardian_v2::history::guardians_retain_evidence_after_compaction_and_resume::unknown_luna_compatibility'
    'suite::v2::guardian_v2::history::guardians_retain_evidence_after_compaction_and_resume::unknown_producer_preserves_retained_evidence'
    'suite::v2::guardian_v2::history::guardians_retain_evidence_after_compaction_and_resume::unknown_sync_hash_preserves_retained_evidence'
)
$appServerGuards = @(
    'suite::v2::thread_settings_update::provider_selection_integration::provider_selection_same_thread_round_trips_compact_and_restart'
    'suite::v2::thread_settings_update::provider_selection_integration::provider_selection_native_rejection_keeps_cold_route'
)
$coreUnitGuards = @(
    'context_manager::model_history_portability::tests::portability_preserves_native_compaction_across_models_without_crossing_routes'
)
$coreSuiteGuards = @(
    'suite::guardian_cached_score::compacted_cold_resume_respects_guardian_provider_override::full_access'
    'suite::guardian_cached_score::compacted_cold_resume_respects_guardian_provider_override::user_approvals'
)

$groups = @(
    @{
        name = 'app-server'
        package = 'codex-app-server'
        binaryFilter = 'all'
        binary = 'codex-app-server::all'
        scope = @('-p', 'codex-app-server', '--test', 'all')
        tests = @($guardianTests + $appServerGuards)
    }
    @{
        name = 'core-lib'
        package = 'codex-core'
        binaryFilter = 'codex_core'
        binary = 'codex-core'
        scope = @('-p', 'codex-core', '--lib')
        tests = $coreUnitGuards
    }
    @{
        name = 'core-suite'
        package = 'codex-core'
        binaryFilter = 'all'
        binary = 'codex-core::all'
        scope = @('-p', 'codex-core', '--test', 'all')
        tests = $coreSuiteGuards
    }
)

function Write-Receipt([string]$Path, $Value) {
    $Value | ConvertTo-Json -Depth 8 | Set-Content -LiteralPath $Path -Encoding utf8
}

function Get-ExpectedIdentifiers {
    foreach ($group in $groups) {
        foreach ($test in $group.tests) {
            "$($group.binary) $test"
        }
    }
}

function Get-GroupFilter($Group) {
    ($Group.tests | ForEach-Object {
        "package(=$($Group.package)) & binary(=$($Group.binaryFilter)) & test(=$($_))"
    }) -join ' | '
}

function Get-SelectedIdentifiers([string]$Path) {
    $listing = Get-Content -LiteralPath $Path -Raw | ConvertFrom-Json -AsHashtable
    foreach ($suite in $listing['rust-suites'].Values) {
        foreach ($test in $suite.testcases.GetEnumerator()) {
            if ($test.Value.'filter-match'.status -eq 'matches') {
                "$($suite['binary-id']) $($test.Key)"
            }
        }
    }
}

function Invoke-NextestList($Group) {
    $output = Join-Path $env:RESCUE_DIAGNOSTIC_RECEIPTS "selected-$($Group.name).json"
    $stderr = Join-Path $env:RESCUE_DIAGNOSTIC_RECEIPTS "list-$($Group.name).stderr.log"
    $scope = $Group.scope
    $filter = Get-GroupFilter $Group
    $buildJobs = [int]$env:RESCUE_DIAGNOSTIC_BUILD_JOBS
    cargo nextest list --locked --build-jobs $buildJobs @scope -E $filter --message-format json 1> $output 2> $stderr
    if ($LASTEXITCODE -ne 0) {
        throw "Nextest list failed for $($Group.name) with exit code $LASTEXITCODE."
    }
    $selected = @(Get-SelectedIdentifiers $output | Sort-Object -CaseSensitive)
    $expected = @($Group.tests | ForEach-Object { "$($Group.binary) $_" } | Sort-Object -CaseSensitive)
    $actualText = [string]::Join("`n", $selected)
    $expectedText = [string]::Join("`n", $expected)
    if (-not [string]::Equals($actualText, $expectedText, [StringComparison]::Ordinal)) {
        throw "Nextest selected an unexpected set for $($Group.name). Expected $($expected.Count), received $($selected.Count)."
    }
    return $selected
}

Push-Location (Join-Path $repo 'codex-rs')
try {
    if ($Phase -eq 'Prepare') {
        if ($env:GITHUB_ACTIONS -ne 'true' -or $env:GITHUB_REPOSITORY -ne 'tareqhindia/codex' -or
            $env:GITHUB_REF -cne 'refs/heads/rescue/guardian-diagnostic') {
            throw 'The isolated Guardian diagnostic branch and GitHub-hosted workflow are required.'
        }
        if ((git -C $repo rev-parse HEAD) -cne $env:GITHUB_SHA -or
            @(git -C $repo status --porcelain).Count -ne 0) {
            throw 'The diagnostic runner requires the exact clean source commit.'
        }
        $drive = [IO.DriveInfo]::new('D:\')
        if (-not $drive.IsReady -or $drive.AvailableFreeSpace -lt 50GB) {
            throw 'The D: volume requires at least 50 GiB free before test compilation.'
        }
        foreach ($path in @($env:RUNNER_TEMP, $env:USERPROFILE)) {
            $requiredBytes = 8GB
            $pathDrive = [IO.DriveInfo]::new([IO.Path]::GetPathRoot($path))
            if ($pathDrive.AvailableFreeSpace -lt $requiredBytes) {
                throw "The volume for $path requires at least 8 GiB free."
            }
        }
        $os = Get-CimInstance Win32_OperatingSystem
        $memory = [long]$os.FreePhysicalMemory * 1024
        $counters = Get-CimInstance Win32_PerfFormattedData_PerfOS_Memory -ErrorAction SilentlyContinue
        $commit = if ($counters -and $counters.CommitLimit -gt 0) {
            [long]$counters.CommitLimit - [long]$counters.CommittedBytes
        } else {
            [long]$os.FreeVirtualMemory * 1024
        }
        $validationWorkerBudget = 4.5GB
        $memoryWorkers = [Math]::Floor(($memory - 2GB) / $validationWorkerBudget)
        $commitWorkers = [Math]::Floor(($commit - 3GB) / $validationWorkerBudget)
        $workers = [int][Math]::Max(
            0,
            [Math]::Min([Environment]::ProcessorCount, [Math]::Min($memoryWorkers, $commitWorkers))
        )
        if ($workers -lt 1) {
            throw 'The runner lacks the measured RAM or commit headroom for one validation worker.'
        }
        $buildJobs = [Math]::Min(2, $workers)
        $root = 'D:\cx-guardian-diagnostic'
        $receipts = Join-Path $env:RUNNER_TEMP 'guardian-diagnostic-receipts'
        $scratch = Join-Path $root 'tmp'
        $targetDirectory = Join-Path $root 'target'
        if ((Test-Path $root) -or (Test-Path $receipts)) {
            throw 'Expected fresh diagnostic output directories on the hosted runner.'
        }
        New-Item -ItemType Directory -Path $root, $receipts, $scratch, $targetDirectory | Out-Null
        @(
            "RESCUE_DIAGNOSTIC_RECEIPTS=$receipts"
            "CARGO_TARGET_DIR=$targetDirectory"
            "RESCUE_DIAGNOSTIC_BUILD_JOBS=$buildJobs"
            "TEMP=$scratch"
            "TMP=$scratch"
            'CODEX_GUARDIAN_CHECKPOINT_DIAGNOSTICS=1'
        ) | Add-Content -LiteralPath $env:GITHUB_ENV -Encoding utf8
        Write-Receipt (Join-Path $receipts 'preflight.json') @{
            source = $env:GITHUB_SHA
            branch = $env:GITHUB_REF
            freeDiskBytes = $drive.AvailableFreeSpace
            freeRamBytes = $memory
            commitHeadroomBytes = $commit
            measuredValidationWorkers = $workers
            cargoBuildJobs = $buildJobs
            nextestTestThreads = 1
            expectedSelectedTests = @(Get-ExpectedIdentifiers)
        }
        return
    }

    if (-not (Test-Path -LiteralPath $env:RESCUE_DIAGNOSTIC_RECEIPTS -PathType Container)) {
        throw 'Diagnostic runner preflight is required.'
    }
    if ($Phase -eq 'CacheKey') {
        $link = $env:CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_LINKER
        if (-not (Test-Path -LiteralPath $link -PathType Leaf)) {
            throw 'The MSVC setup step did not provide a resolvable Cargo linker.'
        }
        $cl = (Get-Command cl.exe -CommandType Application).Source
        $parts = [ordered]@{
            baseline = '68bee04c62461278e97c4b88a9b04770aaa8539b'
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
            profiles = 'debug only'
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
        "key=rescue-guardian-diagnostic-compiled-v1-$digest" >> $env:GITHUB_OUTPUT
        Write-Receipt (Join-Path $env:RESCUE_DIAGNOSTIC_RECEIPTS 'compiled-cache-identity.json') @{
            source = $env:GITHUB_SHA
            compatibilitySha256 = $digest
            inputs = $parts
        }
        return
    }
    if ($Phase -eq 'List') {
        $selected = foreach ($group in $groups) { Invoke-NextestList $group }
        $selected = @($selected | Sort-Object -CaseSensitive)
        $expected = @(Get-ExpectedIdentifiers | Sort-Object -CaseSensitive)
        if ([string]::Join("`n", $selected) -cne [string]::Join("`n", $expected)) {
            throw "The focused Guardian selection must contain exactly $($expected.Count) tests."
        }
        $selected | Set-Content -LiteralPath (Join-Path $env:RESCUE_DIAGNOSTIC_RECEIPTS 'selected-tests.txt') -Encoding utf8
        Write-Host "Exact selection verified: $($selected.Count) tests."
        return
    }
    if ($Phase -eq 'Run') {
        $buildJobs = [int]$env:RESCUE_DIAGNOSTIC_BUILD_JOBS
        foreach ($group in $groups) { [void](Invoke-NextestList $group) }
        $failures = @()
        foreach ($group in $groups) {
            $scope = $group.scope
            $filter = Get-GroupFilter $group
            $log = Join-Path $env:RESCUE_DIAGNOSTIC_RECEIPTS "nextest-$($group.name).log"
            cargo nextest run --locked --build-jobs $buildJobs --test-threads 1 --no-fail-fast --success-output immediate @scope -E $filter *> $log
            if ($LASTEXITCODE -ne 0) {
                $failures += "$($group.name)=$LASTEXITCODE"
            }
        }
        if ($failures.Count -gt 0) {
            throw "Targeted Nextest groups failed: $($failures -join ', ')."
        }
        return
    }
    if ($Phase -eq 'MeasureCache') {
        $directories = @(
            (Join-Path $env:CARGO_TARGET_DIR "$target/debug/.fingerprint")
            (Join-Path $env:CARGO_TARGET_DIR "$target/debug/build")
            (Join-Path $env:CARGO_TARGET_DIR "$target/debug/deps")
            (Join-Path $env:CARGO_TARGET_DIR 'debug/.fingerprint')
            (Join-Path $env:CARGO_TARGET_DIR 'debug/build')
            (Join-Path $env:CARGO_TARGET_DIR 'debug/deps')
        )
        $bytes = 0L
        $excludedExecutableBytes = 0L
        foreach ($directory in $directories) {
            if (Test-Path -LiteralPath $directory -PathType Container) {
                $files = @(Get-ChildItem -LiteralPath $directory -File -Recurse -Force)
                if ([IO.Path]::GetFileName($directory) -eq 'deps') {
                    $excluded = @($files | Where-Object Extension -eq '.exe')
                    if ($excluded.Count -gt 0) {
                        $excludedExecutableBytes += [long](($excluded | Measure-Object -Property Length -Sum).Sum)
                    }
                    $files = @($files | Where-Object Extension -ne '.exe')
                }
                if ($files.Count -gt 0) {
                    $bytes += [long](($files | Measure-Object -Property Length -Sum).Sum)
                }
            }
        }
        $cacheable = $bytes -gt 0 -and $bytes -le 4GB
        $cargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $env:USERPROFILE '.cargo' }
        $dependencyBytes = 0L
        foreach ($directory in @('registry/cache', 'registry/index')) {
            $path = Join-Path $cargoHome $directory
            if (Test-Path -LiteralPath $path -PathType Container) {
                $files = @(Get-ChildItem -LiteralPath $path -File -Recurse -Force)
                if ($files.Count -gt 0) {
                    $dependencyBytes += [long](($files | Measure-Object -Property Length -Sum).Sum)
                }
            }
        }
        $dependenciesCacheable = $dependencyBytes -gt 0 -and $dependencyBytes -le 2GB
        Write-Receipt (Join-Path $env:RESCUE_DIAGNOSTIC_RECEIPTS 'compiled-cache-size.json') @{
            compiledBytes = $bytes
            compiledMaximumBytes = 4GB
            compiledCacheable = $cacheable
            excludedDependencyExecutablesBytes = $excludedExecutableBytes
            dependencyBytes = $dependencyBytes
            dependencyMaximumBytes = 2GB
            dependenciesCacheable = $dependenciesCacheable
        }
        @(
            "compiled-cacheable=$($cacheable.ToString().ToLowerInvariant())"
            "dependencies-cacheable=$($dependenciesCacheable.ToString().ToLowerInvariant())"
        ) >> $env:GITHUB_OUTPUT
        return
    }
} finally {
    Pop-Location
}
