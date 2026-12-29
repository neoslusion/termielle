# Measures what a running program costs: processor time, wakeups and memory, in
# total and per thread. It only reads; the program is not touched. Run it on
# Termielle and on another shell under the same conditions to compare them.
#
#   pwsh scripts/measure.ps1 -Seconds 30
#   pwsh scripts/measure.ps1 -Name smooth
param(
    [string]$Name = 'termielle-app',
    [ValidateRange(1, 600)][int]$Seconds = 30
)
$ErrorActionPreference = 'Stop'
$PSStyle.OutputRendering = 'PlainText'

Add-Type -Namespace Measure -Name Native -MemberDefinition @'
[DllImport("kernel32.dll")] public static extern IntPtr OpenThread(uint access, bool inherit, uint id);
[DllImport("kernel32.dll")] public static extern bool CloseHandle(IntPtr handle);
[DllImport("kernel32.dll", CharSet = CharSet.Unicode)] public static extern int GetThreadDescription(IntPtr thread, out IntPtr text);
[DllImport("kernel32.dll")] public static extern IntPtr LocalFree(IntPtr memory);
[DllImport("ntdll.dll")] public static extern int NtQueryInformationThread(IntPtr thread, int what, out long value, int size, IntPtr written);
'@

# The name a thread was given, else the module its code starts in.
function Get-ThreadLabel([uint32]$Id, $Modules) {
    # THREAD_QUERY_INFORMATION
    $handle = [Measure.Native]::OpenThread(0x0040, $false, $Id)
    if ($handle -eq [IntPtr]::Zero) { return '(gone)' }
    try {
        $text = [IntPtr]::Zero
        if ([Measure.Native]::GetThreadDescription($handle, [ref]$text) -ge 0) {
            $label = [Runtime.InteropServices.Marshal]::PtrToStringUni($text)
            [void][Measure.Native]::LocalFree($text)
            if ($label) { return $label }
        }
        $start = 0L
        # 9: ThreadQuerySetWin32StartAddress
        if ([Measure.Native]::NtQueryInformationThread($handle, 9, [ref]$start, 8, [IntPtr]::Zero) -ne 0) { return '?' }
        $module = $Modules | Where-Object {
            $base = $_.BaseAddress.ToInt64()
            $start -ge $base -and $start -lt $base + $_.ModuleMemorySize
        } | Select-Object -First 1
        return "[$($module.ModuleName ?? '?')]"
    } finally { [void][Measure.Native]::CloseHandle($handle) }
}

$processes = @(Get-Process -Name $Name -ErrorAction SilentlyContinue)
if (-not $processes) { throw "$Name is not running" }
$filter = ($processes.Id | ForEach-Object { "IDProcess=$_" }) -join ' OR '

function Get-Sample {
    $threads = @{}
    # Raw counters: totals since the thread started, times in 100 ns.
    Get-CimInstance Win32_PerfRawData_PerfProc_Thread -Filter $filter | ForEach-Object {
        $threads["$($_.IDProcess)/$($_.IDThread)"] = $_
    }
    $threads
}

$first = Get-Sample
Start-Sleep -Seconds $Seconds
$second = Get-Sample

$modules = @{}
foreach ($process in $processes) { $modules[$process.Id] = @($process.Modules) }
$rows = foreach ($key in $second.Keys) {
    $b = $second[$key]
    $a = $first[$key]
    # A thread that started in between counts from zero.
    $cpu0 = if ($a) { $a.PercentProcessorTime } else { 0 }
    $switches0 = if ($a) { $a.ContextSwitchesPersec } else { 0 }
    $elapsed = if ($a) { ($b.Timestamp_Sys100NS - $a.Timestamp_Sys100NS) / 1e7 } else { $Seconds }
    [pscustomobject]@{
        Process      = $b.IDProcess
        Thread       = Get-ThreadLabel $b.IDThread $modules[[int]$b.IDProcess]
        'CPU % core' = [math]::Round(($b.PercentProcessorTime - $cpu0) / 1e5 / $elapsed, 3)
        'Wakeups/s'  = [math]::Round(($b.ContextSwitchesPersec - $switches0) / $elapsed, 1)
    }
}

foreach ($process in $processes) {
    $process.Refresh()
    if ($process.HasExited) { "$($process.Id) exited while it was measured"; continue }
    $own = @($rows | Where-Object Process -EQ $process.Id)
    '{0} ({1}): {2:n2} % of one core, {3:n1} wakeups/s, {4:n1} MB private, {5} threads' -f $Name, $process.Id,
        ($own | Measure-Object 'CPU % core' -Sum).Sum, ($own | Measure-Object 'Wakeups/s' -Sum).Sum,
        ($process.PrivateMemorySize64 / 1MB), $own.Count
}
$rows | Where-Object { $_.'Wakeups/s' -gt 0 } | Sort-Object 'CPU % core', 'Wakeups/s' -Descending |
    Select-Object -First 15 | Format-Table -AutoSize
