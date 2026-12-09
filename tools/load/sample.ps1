param([string]$Output, [int]$Seconds = 2)
$inv = [Globalization.CultureInfo]::InvariantCulture
$previous = @{}
"t,role,pid,cpu_cores,threads,ws_mb" | Out-File -Encoding utf8 $Output
while ($true) {
  $t = [DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds()
  $processes = Get-CimInstance Win32_Process -Filter "Name='rl-tools.exe' OR Name='rl-tools-lv.exe' OR Name='java.exe'"
  foreach ($s in $processes) {
    $role = if ($s.CommandLine -match 'Lavalink.jar') { 'lavalink' } elseif ($s.CommandLine -match ' load') { 'load' } elseif ($s.CommandLine -match 'fake-discord') { 'fake' } elseif ($s.CommandLine -match ' serve') { 'serve' } else { 'other' }
    $p = Get-Process -Id $s.ProcessId -ErrorAction SilentlyContinue
    if (-not $p) { continue }
    $cpu = $p.TotalProcessorTime.TotalSeconds
    $usage = 0.0
    if ($previous.ContainsKey($s.ProcessId)) {
      $o = $previous[$s.ProcessId]
      $usage = ($cpu - $o.cpu) / (($t - $o.t) / 1000.0)
    }
    $previous[$s.ProcessId] = @{ cpu = $cpu; t = $t }
    ("{0},{1},{2},{3},{4},{5}" -f $t, $role, $s.ProcessId, $usage.ToString('F2', $inv), $p.Threads.Count, [math]::Round($p.WorkingSet64 / 1MB)) | Out-File -Append -Encoding utf8 $Output
  }
  Start-Sleep -Seconds $Seconds
}
