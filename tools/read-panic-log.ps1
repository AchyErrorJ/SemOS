#requires -Version 5
<#
.SYNOPSIS
  Read a SemOS panic dump from a block device or disk image.

.DESCRIPTION
  On legacy raw SemOS media, a panic writes a 65 KiB snapshot (header +
  scrollback ring) to the final 130 sectors — see panic_dump.rs. GPT systems
  instead place it at the end of the SEMOS_STATE partition; read those from
  the fallback kernel with `paniclog`, not from the physical disk end.

  This script reads the legacy raw area from a disk image using only built-in
  PowerShell. The scrollback content is plain ASCII and is printed directly.

.PARAMETER Path
  Path to a legacy raw SemOS disk image. Example:
    F:\Software\ArmKernel3\sata.img

.PARAMETER SectorSize
  Sector size of the underlying device. Defaults to 512. Override if the
  device reports something else (some NVMe drives do 4096).

.EXAMPLE
  .\tools\read-panic-log.ps1 -Path F:\Software\ArmKernel3\sata.img

.EXAMPLE
  # GPT systems: boot the known-good SemOS kernel and run:
  paniclog
#>
param(
    [Parameter(Mandatory=$true)] [string] $Path,
    [int] $SectorSize = 512
)

$ErrorActionPreference = 'Stop'

# Open the device/file. Raw \\.\PhysicalDriveN requires Admin; image files
# don't. ReadWrite share so we don't fight other openers (we don't write here).
$fs = [System.IO.File]::Open($Path, 'Open', 'Read', 'ReadWrite')
try {
    # For a regular file, Length is the file size. For a raw device handle,
    # Length isn't always reliable — fall back to a Seek-to-End trick.
    $size = $fs.Length
    if ($size -le 0) {
        $size = $fs.Seek(0, 'End')
        $fs.Seek(0, 'Begin') | Out-Null
    }
    if ($size -le 0) {
        throw "Could not determine size of $Path"
    }
    # Last 130 sectors = 1 header + 128 scrollback + 1 slack.
    $totalSectors = 130
    $dumpBytes = $totalSectors * $SectorSize
    if ($size -lt $dumpBytes) {
        throw "$Path is too small (${size}B) for a 130-sector dump area."
    }
    $start = $size - $dumpBytes
    $fs.Seek($start, 'Begin') | Out-Null
    $buf = New-Object byte[] $dumpBytes
    $read = $fs.Read($buf, 0, $dumpBytes)
    if ($read -lt $dumpBytes) {
        Write-Warning "Short read: wanted $dumpBytes B, got $read B."
    }
} finally {
    $fs.Close()
}

# Verify magic.
$magic = [System.Text.Encoding]::ASCII.GetString($buf, 0, 8)
if ($magic -ne 'PANICLOG') {
    Write-Error "No PANICLOG magic at last sector (got '$magic'). Either no panic was dumped to this device, or the dump area is somewhere else."
    return
}

$version = [BitConverter]::ToUInt32($buf, 8)
$tick    = [BitConverter]::ToUInt64($buf, 12)
$sbLen   = [BitConverter]::ToUInt32($buf, 20)
$rLen    = [BitConverter]::ToUInt32($buf, 24)
$reason  = [System.Text.Encoding]::ASCII.GetString($buf, 28, $rLen)

Write-Host "SemOS panic dump (version $version)" -ForegroundColor Yellow
# Kernel timer = SCHEDULER_TICK_HZ ≈ 62 Hz (LAPIC bus / 16 / 1e6 on QEMU).
# Real hardware may differ slightly; this estimate is informational.
$secs = [math]::Round($tick / 62, 1)
Write-Host "Tick at panic: $tick (~${secs}s since boot)"
Write-Host ""
Write-Host "Panic reason:" -ForegroundColor Yellow
Write-Host "  $reason"
Write-Host ""
Write-Host "--- Scrollback ($sbLen B) ---" -ForegroundColor Yellow
if ($sbLen -gt 0) {
    $sbStart = $SectorSize
    $sbBytes = [Math]::Min([int]$sbLen, ($totalSectors - 2) * $SectorSize)
    [System.Text.Encoding]::ASCII.GetString($buf, $sbStart, $sbBytes)
}
