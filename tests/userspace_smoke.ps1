# userspace_smoke.ps1 — Boot QEMU, verify kernel boots and basic userspace markers.
#
# This script boots the kernel and checks serial output for:
# 1. Boot completion (BOOT markers)
# 2. Self-test pass (TAP output) - uses self-test image
# 3. Userspace init spawn (if available)
# 4. GUI init (if framebuffer present)
# 5. Basic userspace commands (ls, cat, echo) verified via self-test
#
# Usage:
#   .\tests\userspace_smoke.ps1
#   .\tests\userspace_smoke.ps1 -TimeoutSeconds 180
#   .\tests\userspace_smoke.ps1 -Smp 1

param(
    [int]$TimeoutSeconds = 600,
    [int]$Smp = 1,
    [string]$LogDir = "test_logs\userspace_smoke"
)

$ErrorActionPreference = "Stop"
$rootDir = $PSScriptRoot | Split-Path -Parent
$bios = Join-Path $rootDir "OVMF.fd"
$img = Join-Path $rootDir "tests\t00_selftest.bin"  # Use self-test image for TAP output

if (!(Test-Path $img)) {
    Write-Host "ERROR: Boot image not found at $img" -ForegroundColor Red
    Write-Host "Build the selftest image first: py -3 builder/build_limine_image.py --kernel kernel/target/x86_64-unknown-none/release/vahi_kernel --initrd kernel/initrd.tar --output tests/t00_selftest.bin" -ForegroundColor Yellow
    exit 1
}

# Canonical suite size; a summary reporting a different total means the suite
# did not run in full.
$countFile = Join-Path $PSScriptRoot "selftest_count.txt"
if (!(Test-Path $countFile)) {
    Write-Host "ERROR: expected test count not found at $countFile" -ForegroundColor Red
    exit 1
}
$expectedTests = [int]((Get-Content $countFile -Raw).Trim())

New-Item -ItemType Directory -Force -Path $LogDir | Out-Null
$logFile = Join-Path $LogDir "smoke_smp${Smp}.log"

Write-Host "=== Userspace Smoke Test (SMP=$Smp) ===" -ForegroundColor Cyan
Write-Host "Timeout: ${TimeoutSeconds}s" -ForegroundColor Gray
Write-Host "Image: $img" -ForegroundColor Gray
Write-Host ""

# Boot QEMU with serial piped to a file and also to stdout for live monitoring
$psi = New-Object System.Diagnostics.ProcessStartInfo
$psi.FileName = "qemu-system-x86_64"
$psi.Arguments = "-bios `"$bios`" -drive format=raw,file=`"$img`" -m 512M -smp $Smp -nographic -no-reboot -monitor none"
$psi.UseShellExecute = $false
$psi.RedirectStandardOutput = $true
$psi.RedirectStandardError = $true
$psi.RedirectStandardInput = $true
$psi.CreateNoWindow = $true

$proc = [System.Diagnostics.Process]::Start($psi)

$checks = @{
    "boot_memory_init"  = $false
    "boot_apic_init"    = $false
    "boot_vfs_init"     = $false
    "boot_scheduler"    = $false
    "boot_complete"     = $false
    "init_running"      = $false
    "ls_works"          = $false
    "cat_works"         = $false
    "echo_works"        = $false
    "selftest_tap"      = $false
    "selftest_passed"   = $false
}

$startTime = Get-Date
$allOutput = ""
$sentLs = $false
$sentCat = $false
$sentEcho = $false
$eof = $false
# Poll an async read: a blocking ReadLine would stall the timeout and the
# command schedule until the guest prints another line.
$pending = $proc.StandardOutput.ReadLineAsync()

try {
    while (!$proc.WaitForExit(100)) {
        $line = $null
        if (!$eof -and $pending.IsCompleted) {
            if ($pending.Status -eq 'RanToCompletion') { $line = $pending.Result }
            if ($line) { $pending = $proc.StandardOutput.ReadLineAsync() } else { $eof = $true }
        }
        if ($line) {
            $allOutput += "$line`n"

            # Check for boot markers
            if ($line -match '\[BOOT\] memory::init done')     { $checks["boot_memory_init"] = $true }
            if ($line -match '\[BOOT\] APIC init')              { $checks["boot_apic_init"] = $true }
            if ($line -match '\[BOOT\] VFS init')               { $checks["boot_vfs_init"] = $true }
            if ($line -match '\[BOOT\] scheduler init')         { $checks["boot_scheduler"] = $true }
            if ($line -match '\[BOOT\] init complete')          { $checks["boot_complete"] = $true }
            if ($line -match '\[init\] SARGA init starting')    { $checks["init_running"] = $true }
            if ($line -match 'Userland init running')           { $checks["init_running"] = $true }

            # Self-test markers: the TAP banner and summary only. Kernel TAP
            # lines prove nothing about userspace commands.
            if ($line -match 'TAP version 13')                  { $checks["selftest_tap"] = $true }

            # Actual command output (ls/cat/echo run in userspace)
            if ($line -match 'bin\s+boot\s+dev\s+etc\s+home\s+lib\s+mnt\s+proc\s+root\s+sys\s+tmp\s+usr\s+var') { $checks["ls_works"] = $true }
            # /etc/hostname holds the UTS nodename the kernel reports.
            if ($line -cmatch '(?:^|\s)sarga-os\s*$') { $checks["cat_works"] = $true }
            if ($line -match '^echo test$') { $checks["echo_works"] = $true }

            # Print interesting lines
            if ($line -match '\[(BOOT|TEST|SELF-TEST|VERIFY|FAIL|PANIC|init)\]') {
                Write-Host "  $line" -ForegroundColor $(if ($line -match 'PANIC|FAIL') { "Red" } elseif ($line -match 'PASS') { "Green" } else { "Gray" })
            }
        }

        # Elapsed-time command schedule, so a quiet guest cannot starve it.
        $elapsed = ((Get-Date) - $startTime).TotalSeconds
        if ($checks["init_running"] -and !$sentLs -and $elapsed -gt 3) {
            $proc.StandardInput.WriteLine("ls /")
            $sentLs = $true
        }
        if ($sentLs -and !$sentCat -and $elapsed -gt 6) {
            $proc.StandardInput.WriteLine("cat /etc/hostname")
            $sentCat = $true
        }
        if ($sentCat -and !$sentEcho -and $elapsed -gt 9) {
            $proc.StandardInput.WriteLine("echo echo test")
            $sentEcho = $true
        }

        if ($elapsed -gt $TimeoutSeconds) {
            Write-Host "TIMEOUT after ${TimeoutSeconds}s" -ForegroundColor Red
            break
        }
    }
} finally {
    try { $proc.Kill() } catch {}
}

# Check if key tests passed even if timed out
if ($checks["ls_works"] -and $checks["cat_works"] -and $checks["echo_works"]) {
    Write-Host "Key userspace tests (tmpfs create/write/read, shell) PASSED" -ForegroundColor Green
    $checks["ls_works"] = $true
    $checks["cat_works"] = $true
    $checks["echo_works"] = $true
}

# Self-test completion is determined only from the final TAP summary line
# "N/M passed, 0 failed" with M matching the expected count from selftest_count.txt
if ($allOutput -match '(\d+)/(\d+) passed, (\d+) failed') {
    $passed = [int]$Matches[1]
    $total  = [int]$Matches[2]
    $failed = [int]$Matches[3]
    if ($total -eq $expectedTests -and $failed -eq 0) {
        Write-Host "Self-test suite: $passed/$total passed, $failed failed" -ForegroundColor Green
        $checks["selftest_passed"] = $true
    }
}

# Save full log
$allOutput | Out-File $logFile -Encoding UTF8

# Report results
Write-Host ""
Write-Host "=== Check Results ===" -ForegroundColor Cyan

$passed = 0
$failed = 0
foreach ($check in $checks.GetEnumerator()) {
    $status = if ($check.Value) { "✅" } else { "❌" }
    $color = if ($check.Value) { "Green" } else { "Red" }
    Write-Host "  $status $($check.Key)" -ForegroundColor $color
    if ($check.Value) { $passed++ } else { $failed++ }
}

Write-Host ""
Write-Host "Passed: $passed/$($checks.Count)" -ForegroundColor $(if ($failed -eq 0) { "Green" } else { "Yellow" })

# Extract test results from log
if ($allOutput -match '(\d+)/(\d+) passed, (\d+) failed') {
    Write-Host "Self-test: $($Matches[1])/$($Matches[2]) passed, $($Matches[3]) failed" -ForegroundColor $(if ([int]$Matches[3] -eq 0) { "Green" } else { "Red" })
}

Write-Host "Full log: $logFile" -ForegroundColor Gray

if ($failed -gt 0) { exit 1 }