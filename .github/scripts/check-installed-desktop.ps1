param([Parameter(Mandatory)][string]$App)
$ErrorActionPreference = 'Stop'

function Read-Status([string]$Path) {
    if (Test-Path -LiteralPath $Path) {
        try { return Get-Content -LiteralPath $Path -Raw | ConvertFrom-Json }
        catch { return $null }
    }
}

foreach ($mode in 'folders', 'qdrant') {
    $profile = Join-Path $env:RUNNER_TEMP "les-tauri-$mode"
    $folder = (New-Item -ItemType Directory -Path "$profile-documents").FullName
    $source = Join-Path $folder 'Revision.txt'
    Set-Content -LiteralPath $source -Value 'Pressure is 17 Pa.' -Encoding utf8
    $info = [Diagnostics.ProcessStartInfo]::new((Join-Path $App 'les-light.exe'))
    $info.UseShellExecute = $false
    foreach ($arg in @('--smoke-hidden', '--state', $profile)) { $info.ArgumentList.Add($arg) }
    if ($mode -eq 'folders') { $info.ArgumentList.Add('--folders-only') }
    $process = [Diagnostics.Process]::Start($info)
    try {
        $deadline = [datetime]::UtcNow.AddSeconds(90)
        do {
            if ($process.HasExited) { throw "Tauri exited early in $mode." }
            $desktop = Read-Status (Join-Path $profile 'desktop-status.json')
            $runtime = Read-Status (Join-Path $profile 'launcher-status.json')
            if ($desktop.phase -eq 'loaded' -and $runtime.phase -eq 'ready') { break }
            Start-Sleep -Milliseconds 400
        } while ([datetime]::UtcNow -lt $deadline)
        if ($desktop.phase -ne 'loaded' -or $runtime.phase -ne 'ready') { throw "WebView did not load in $mode." }
        $url = [uri]$desktop.url
        $origin = $url.GetLeftPart([UriPartial]::Authority)
        if ($url.AbsolutePath -ne '/app/' -or $url.Host -ne '127.0.0.1' -or $origin -ne $runtime.api_url.TrimEnd('/')) {
            throw 'Unexpected desktop navigation.'
        }
        if ([bool]$runtime.qdrant_pid -ne ($mode -eq 'qdrant')) { throw "Unexpected Qdrant process in $mode." }
        $headers = @{Origin=$origin}
        $null = Invoke-WebRequest "$origin/folders/" -TimeoutSec 10
        $null = Invoke-WebRequest "$origin/folders/api/switch-root" -Method Post -Headers $headers -ContentType 'application/json' -Body (@{path=$folder} | ConvertTo-Json)
        $deadline = [datetime]::UtcNow.AddSeconds(30)
        do {
            $catalog = Invoke-RestMethod "$origin/folders/api/status" -TimeoutSec 10
            if ($catalog.phase -eq 'ready') { break }
            Start-Sleep -Milliseconds 400
        } while ([datetime]::UtcNow -lt $deadline)
        if ($catalog.phase -ne 'ready') { throw "Folder did not finish indexing in $mode." }
        $hits = (Invoke-RestMethod "$origin/folders/api/search?q=pressure" -TimeoutSec 10).hits
        if ($hits.Count -ne 1 -or $hits[0].name -ne 'Revision.txt') { throw "Installed search missed the document in $mode." }
        Set-Content -LiteralPath $source -Value 'Pressure is 29 Pa.' -Encoding utf8
        $quote = Invoke-RestMethod "$origin/folders/api/file/$($hits[0].id)/ask" -Method Post -Headers $headers -ContentType 'application/json' -Body '{"question":"pressure"}'
        if ($quote.citations[0].text -notmatch '29 Pa') { throw "Citation did not follow the original in $mode." }
        $owner = Read-Status (Join-Path $profile 'supervisor-status.json')
        if ($owner.pid -ne $process.Id -or $owner.launch_id -notmatch '^\d+-\d+$') { throw 'Incorrect owner for test profile.' }
        New-Item -ItemType File -Path (Join-Path $profile "desktop-stop-$($owner.launch_id).request") | Out-Null
        if (-not $process.WaitForExit(30000) -or $process.ExitCode -ne 0) { throw "Desktop did not shut down cleanly in $mode." }
        Write-Host "Verified installed Tauri WebView, vector mode, search, current citation and shutdown ($mode)."
    } finally {
        if (-not $process.HasExited) { $process.Kill($true); $process.WaitForExit(10000) | Out-Null }
        $process.Dispose()
    }
}
