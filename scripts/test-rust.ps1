$ErrorActionPreference = "Stop"
Set-StrictMode -Version Latest

# Windows entry point for the Rust test gate. Unix hosts use test-rust.sh,
# which additionally raises the inherited file-descriptor soft limit.

$repoRoot = Split-Path -Parent $PSScriptRoot
$cargoArgs = @($args)
$phases = @("ordinary", "scale")
$validPhases = @("ordinary", "scale", "scale-claims", "scale-roots", "scale-planning")
if ($cargoArgs.Count -gt 0) {
    if ($cargoArgs[0] -ceq "--phase") {
        if ($cargoArgs.Count -ne 2 -or $cargoArgs[1] -cnotin $validPhases) {
            [Console]::Error.WriteLine("Usage: test-rust.ps1 --phase ordinary|scale|scale-claims|scale-roots|scale-planning")
            exit 2
        }
        $phases = @($cargoArgs[1])
        $cargoArgs = @()
    } else {
        $phases = @("ordinary")
    }
}
$previousBuildJobs = $env:CARGO_BUILD_JOBS
$previousTestThreads = $env:RUST_TEST_THREADS
$processorCount = [Math]::Max(1, [Environment]::ProcessorCount)

function Format-EffectiveBuildJobs {
    param(
        [Parameter(Mandatory = $true)][string]$Setting,
        [Parameter(Mandatory = $true)][string]$DirectiveOrigin,
        [Parameter(Mandatory = $true)][int]$CpuCount
    )
    if ($Setting -ceq "default") {
        return "$CpuCount ($DirectiveOrigin=default)"
    }
    $parsed = [int]$Setting
    if ($parsed -lt 0) {
        $effective = [Math]::Max(1L, [long]$CpuCount + [long]$parsed)
        return "$effective ($DirectiveOrigin=$parsed)"
    }
    return [string]$parsed
}

# Cap Cargo build jobs conservatively on Windows so parallel rustc/link.exe
# invocations stay within commit memory limits unless the caller overrides
# CARGO_BUILD_JOBS (which accepts a non-zero integer or "default").
$buildJobs = if ($env:CARGO_BUILD_JOBS) {
    $env:CARGO_BUILD_JOBS
} else {
    [string][Math]::Max(1, [Math]::Min(2, $processorCount))
}

if ($buildJobs -cne "default") {
    $parsedBuildJobs = 0
    if ($buildJobs -notmatch '^[+-]?[0-9]+\z' -or -not [int]::TryParse($buildJobs, [ref]$parsedBuildJobs) -or $parsedBuildJobs -eq 0 -or $parsedBuildJobs -eq [int]::MinValue) {
        [Console]::Error.WriteLine("CARGO_BUILD_JOBS must be a non-zero integer or 'default'; got '$buildJobs'.")
        exit 2
    }
    $buildJobs = [string]$parsedBuildJobs
}

# Eight threads measured fastest of 4, 8, 12 and 24 on a 24-core Windows host
# (16+ concurrent git.exe/engram.exe spawns regress under Windows CreateProcess/Defender).
$testThreadsVar = "ENGRAM_TEST_THREADS"
$testThreads = if ($env:ENGRAM_TEST_THREADS) {
    $env:ENGRAM_TEST_THREADS
} elseif ($env:RUST_TEST_THREADS) {
    $testThreadsVar = "RUST_TEST_THREADS"
    $env:RUST_TEST_THREADS
} else {
    [string][Math]::Max(1, [Math]::Min(8, $processorCount))
}

$parsedTestThreads = 0
if ($testThreads -notmatch '^\+?[0-9]+\z' -or -not [int]::TryParse($testThreads, [ref]$parsedTestThreads) -or $parsedTestThreads -le 0) {
    [Console]::Error.WriteLine("$testThreadsVar must be a positive integer; got '$testThreads'.")
    exit 2
}
$testThreads = [string]$parsedTestThreads

# Reflect explicit passthrough Cargo (--jobs/-j before --) and libtest
# (--test-threads after --) flags in the banner so logged counts match what
# Cargo and libtest actually use.
$bannerBuildJobs = Format-EffectiveBuildJobs -Setting $buildJobs -DirectiveOrigin "CARGO_BUILD_JOBS" -CpuCount $processorCount
$bannerTestThreads = $testThreads
if ($cargoArgs.Count -gt 0) {
    $cargoValueFlags = @(
        "-p", "--package", "-F", "--features", "--target", "--target-dir",
        "--manifest-path", "--color", "--message-format", "--profile",
        "--config", "-Z", "-C", "--artifact-dir", "--lockfile-path", "--exclude"
    )
    $libtestValueFlags = @("--format", "--color", "--logfile", "--skip", "-Z")
    $inLibtest = $false
    $cliBuildJobsCount = 0
    $cliBuildJobs = $null
    $cliTestThreadsCount = 0
    $cliTestThreads = $null
    for ($i = 0; $i -lt $cargoArgs.Count; $i++) {
        $arg = [string]$cargoArgs[$i]
        if (-not $inLibtest) {
            if ($arg -ceq "--") {
                $inLibtest = $true
                continue
            }
            if ($arg -ceq "--jobs" -or $arg -cmatch '^-[vqr]*j\z') {
                $cliBuildJobsCount++
                if ($i + 1 -lt $cargoArgs.Count) {
                    $cliBuildJobs = [string]$cargoArgs[$i + 1]
                    $i++
                } else {
                    $cliBuildJobs = ""
                }
                continue
            }
            if ($arg -cmatch '(?s)^--jobs=(.*)\z') {
                $cliBuildJobsCount++
                $cliBuildJobs = $Matches[1]
                continue
            }
            if ($arg -cmatch '(?s)^-[vqr]*j=?(.+)\z') {
                $cliBuildJobsCount++
                $cliBuildJobs = $Matches[1]
                continue
            }
            if ($arg -cin $cargoValueFlags) {
                if ($i + 1 -lt $cargoArgs.Count) { $i++ }
                continue
            }
        } else {
            if ($arg -ceq "--") {
                break
            }
            if ($arg -ceq "--test-threads") {
                $cliTestThreadsCount++
                if ($i + 1 -lt $cargoArgs.Count) {
                    $cliTestThreads = [string]$cargoArgs[$i + 1]
                    $i++
                } else {
                    $cliTestThreads = ""
                }
                continue
            }
            if ($arg -cmatch '(?s)^--test-threads=(.*)\z') {
                $cliTestThreadsCount++
                $cliTestThreads = $Matches[1]
                continue
            }
            if ($arg -cin $libtestValueFlags) {
                if ($i + 1 -lt $cargoArgs.Count) { $i++ }
                continue
            }
        }
    }

    if ($cliBuildJobsCount -gt 1) {
        $bannerBuildJobs = "invalid"
    } elseif ($cliBuildJobsCount -eq 1) {
        $parsedCliJobs = 0
        if ($cliBuildJobs -ceq "default") {
            $bannerBuildJobs = Format-EffectiveBuildJobs -Setting "default" -DirectiveOrigin "--jobs" -CpuCount $processorCount
        } elseif ($cliBuildJobs -cmatch '^[+-]?[0-9]+\z' -and [int]::TryParse($cliBuildJobs, [ref]$parsedCliJobs) -and $parsedCliJobs -ne 0 -and $parsedCliJobs -ne [int]::MinValue) {
            $bannerBuildJobs = Format-EffectiveBuildJobs -Setting ([string]$parsedCliJobs) -DirectiveOrigin "--jobs" -CpuCount $processorCount
        } else {
            $bannerBuildJobs = "invalid"
        }
    }
    if ($cliTestThreadsCount -gt 1) {
        $bannerTestThreads = "invalid"
    } elseif ($cliTestThreadsCount -eq 1) {
        $parsedCliThreads = 0
        if ($cliTestThreads -cmatch '^\+?[0-9]+\z' -and [int]::TryParse($cliTestThreads, [ref]$parsedCliThreads) -and $parsedCliThreads -gt 0) {
            $bannerTestThreads = [string]$parsedCliThreads
        } else {
            $bannerTestThreads = "invalid"
        }
    }
}

Push-Location $repoRoot
try {
    $env:CARGO_BUILD_JOBS = $buildJobs
    $env:RUST_TEST_THREADS = $testThreads
    Write-Output "Rust test gate: fd soft limit=n/a (Windows), build jobs=$bannerBuildJobs, test threads=$bannerTestThreads"

    foreach ($phase in $phases) {
        switch ($phase) {
            "ordinary" {
                & node scripts/test-temp.mjs -- cargo test @cargoArgs
                if ($LASTEXITCODE -eq 0 -and $cargoArgs.Count -eq 0) {
                    # The real-HTTPS data-branch workflows are ignored in the run above so
                    # that their supervised children never share the host with the rest of
                    # the suite; this pass runs exactly those, one child at a time.
                    Write-Output "Rust isolated gate: Windows HTTPS data-branch workflows"
                    # A filter that matches nothing would pass with "0 passed"; count what ran.
                    $isolatedPassed = 0
                    & node scripts/test-temp.mjs -- cargo test --lib data_branch::task_exchange_windows_ -- --ignored --nocapture --test-threads=1 | ForEach-Object {
                        if ($_ -match '^test result: \S+\. (\d+) passed') { $isolatedPassed += [int]$Matches[1] }
                        $_
                    }
                    if ($LASTEXITCODE -eq 0 -and $isolatedPassed -eq 0) {
                        [Console]::Error.WriteLine("Rust isolated gate selected no tests: the data_branch::task_exchange_windows_ filter matched nothing")
                        exit 1
                    }
                } elseif ($LASTEXITCODE -eq 0 -and $cargoArgs.Count -gt 0) {
                    Write-Output "Rust isolated gate skipped: Cargo arguments select the tests; the Windows HTTPS data-branch workflows are ignored unless selected with --ignored"
                }
            }
            "scale" {
                Write-Output "Rust scale gate: claim, root-delta and planning scale budgets (parallel)"
                # Run all three isolated scale families together in one libtest pass so they execute in parallel.
                & node scripts/test-temp.mjs -- cargo test --lib -- --ignored --nocapture claim_validated_mutations_are_bounded_at_project_scale root_delta_scale_ planning_scale_
            }
            "scale-claims" {
                Write-Output "Rust scale gate: claim-validated mutation decode budgets"
                & node scripts/test-temp.mjs -- cargo test --lib claim_validated_mutations_are_bounded_at_project_scale -- --ignored --nocapture
            }
            "scale-roots" {
                Write-Output "Rust scale gate: root delta write bounds and historical cost measurements"
                # Intentionally include future ignored tests in the root_delta_scale_ family (substring filter).
                & node scripts/test-temp.mjs -- cargo test --lib root_delta_scale_ -- --ignored --nocapture
            }
            "scale-planning" {
                Write-Output "Rust scale gate: planning bounds reached one mutation at a time"
                # Intentionally include future ignored tests in the planning_scale_ family (substring filter).
                & node scripts/test-temp.mjs -- cargo test --lib planning_scale_ -- --ignored --nocapture
            }
        }
        if ($LASTEXITCODE -ne 0) {
            exit $LASTEXITCODE
        }
    }
} finally {
    $env:CARGO_BUILD_JOBS = $previousBuildJobs
    $env:RUST_TEST_THREADS = $previousTestThreads
    Pop-Location
}
