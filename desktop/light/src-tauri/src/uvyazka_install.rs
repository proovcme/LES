use std::{
    os::windows::process::CommandExt,
    path::PathBuf,
    process::{Command, Stdio},
};

// URL, size and digest from the published uvyazka.install.v1 for this release.
// Use the same installation mutex as Uvyazka's own first-install helper.
const INSTALL: &str = r#"
$ErrorActionPreference = 'Stop'
function Test-ExistingUvyazka {
    foreach ($root in @('HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\*',
                        'HKLM:\Software\Microsoft\Windows\CurrentVersion\Uninstall\*',
                        'HKLM:\Software\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall\*')) {
        if (Get-ItemProperty -Path $root -ErrorAction SilentlyContinue | Where-Object DisplayName -eq 'Увязка') { return $true }
    }
    return [bool](Get-Process -Name 'uvyazka-desktop','uvyazka-core' -ErrorAction SilentlyContinue)
}
$mutex = [Threading.Mutex]::new($false,'Local\uvyazka.first-install.v1')
$locked = $false
$directory = $null
$keep = $false
try {
    try { $locked = $mutex.WaitOne(0) } catch [Threading.AbandonedMutexException] { $locked = $true }
    if (!$locked) { throw 'Uvyazka installation is already running.' }
    if (Test-ExistingUvyazka) { exit 3 }
    $directory = Join-Path ([IO.Path]::GetTempPath()) ('les-uvyazka-' + [guid]::NewGuid().ToString('N'))
    $null = New-Item -ItemType Directory -Path $directory
    $installer = Join-Path $directory 'uvyazka-setup.exe'
    $url = 'https://github.com/proovcme/uvyazka/releases/download/v0.4.0-alpha.5/uvyazka_0.4.0-alpha.5_x64-setup.exe'
    $size = 167186604
    & (Join-Path $env:SystemRoot 'System32\curl.exe') --fail --location --silent --show-error --proto '=https' --proto-redir '=https' --max-redirs 5 --max-time 600 --max-filesize $size --output $installer $url
    if ($LASTEXITCODE -ne 0 -or (Get-Item -LiteralPath $installer).Length -ne $size -or
        (Get-FileHash -LiteralPath $installer -Algorithm SHA256).Hash -ne
        'c4dd64b04d569c2c4782d21c8c368eeb70c2ab72fae8aff3e5e34b0dca8587cf') {
        throw 'Uvyazka installer download failed verification.'
    }
    if (Test-ExistingUvyazka) { exit 3 }
    $run = Start-Process -FilePath $installer -ArgumentList '/S' -WindowStyle Hidden -PassThru
    if (!$run.WaitForExit(1800000)) { $keep = $true; throw 'Uvyazka installer is still running.' }
    if ($run.ExitCode -notin @(0,3010)) { throw 'Uvyazka installer failed.' }
    exit 0
} finally {
    if ($directory -and !$keep) {
        if (Test-Path -LiteralPath $installer) { Remove-Item -LiteralPath $installer -Force }
        [IO.Directory]::Delete($directory, $false)
    }
    if ($locked) { $mutex.ReleaseMutex() }
    $mutex.Dispose()
}
"#;

pub fn install() -> Result<(), String> {
    let windows = std::env::var_os("SystemRoot").ok_or("Не найдена папка Windows.")?;
    let shell = PathBuf::from(windows).join("System32/WindowsPowerShell/v1.0/powershell.exe");
    let status = Command::new(shell)
        .args(["-NoProfile", "-NonInteractive", "-Command", INSTALL])
        .env_clear()
        .envs(std::env::vars_os().filter(|(name, _)| {
            !name
                .to_string_lossy()
                .to_ascii_uppercase()
                .starts_with("LES_")
        }))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(0x08000000)
        .status()
        .map_err(|_| "Windows не смогла запустить установку Увязки.")?;
    match status.code() {
        Some(0 | 3) => Ok(()),
        _ => Err(
            "Установка не завершилась. Проверьте доступ к GitHub или скачайте установщик вручную."
                .into(),
        ),
    }
}
