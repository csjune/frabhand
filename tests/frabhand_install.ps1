# Run against the actual native archive, with no network requests or changes to the user's installation.
param([Parameter(Mandatory)][string]$Archive)
$ErrorActionPreference = 'Stop'
$archivePath = (Resolve-Path -LiteralPath $Archive).Path
$hash = (Get-FileHash -LiteralPath $archivePath -Algorithm SHA256).Hash.ToLowerInvariant()
$asset = 'frabhand-windows-x86_64.zip'
$install = Join-Path (Split-Path $PSScriptRoot) 'scripts/install-frabhand.ps1'
$root = Join-Path ([IO.Path]::GetTempPath()) ([guid]::NewGuid().ToString('N'))
$env:FRABHAND_INSTALL_DIR = Join-Path $root 'my bin'
$exe = Join-Path $env:FRABHAND_INSTALL_DIR 'frabhand.exe'
$env:FRABHAND_VERSION = '0.1.0'
$mockBase = 'https://github.com/csjune/frabhand/releases/download/frabhand-v0.1.0'
$corrupt = $false
function Invoke-WebRequest {
    param([switch]$UseBasicParsing, $Uri, $OutFile)
    if ($Uri -eq "$mockBase/$asset") {
        Copy-Item -LiteralPath $archivePath -Destination $OutFile
        if ($corrupt) { Add-Content -LiteralPath $OutFile -Value 'corrupted' }
    } elseif ($Uri -eq "$mockBase/SHA256SUMS") {
        Set-Content -LiteralPath $OutFile -Encoding ascii -Value "$hash  $asset"
    } else { throw "Unexpected request: $Uri" }
}
try {
    & $install
    $env:FRABHAND_HOME = Join-Path $root 'home'
    $diagnostic = & $exe --auth none doctor
    if ($LASTEXITCODE -ne 0 -or !($diagnostic -match '^PowerShell 7\..*pwsh\.exe$')) {
        throw 'PowerShell 7 not detected by the installed executable'
    }
    $result = @('!Write-Output "shared-$($PSVersionTable.PSEdition)"',
                '!!Write-Output "private-$($PSVersionTable.PSEdition)"', '/exit') | & $exe --line --auth none
    if ($LASTEXITCODE -ne 0 -or 'shared-Core' -notin $result -or 'private-Core' -notin $result) {
        throw 'PowerShell user commands did not complete'
    }
    $original = (Get-FileHash -LiteralPath $exe).Hash
    $env:FRABHAND_VERSION = ''
    $mockBase = 'https://github.com/csjune/frabhand/releases/latest/download'
    $corrupt = $true
    try {
        & $install
        throw 'Accepted corrupted ZIP'
    } catch {
        if ($_.Exception.Message -notlike 'SHA256 verification failed*') { throw }
    }
    if ((Get-FileHash -LiteralPath $exe).Hash -ne $original) { throw 'Existing binary changed' }
    $corrupt = $false
    & $install
    if (@(Get-ChildItem $env:FRABHAND_INSTALL_DIR).Count -ne 1) { throw 'Unexpected installation leftovers' }
    # Replacing a running Windows executable must succeed via rename-aside and sweep the backup on next install.
    $psi = [System.Diagnostics.ProcessStartInfo]::new($exe)
    $psi.Arguments = '--line --auth none'
    $psi.UseShellExecute = $false
    $psi.RedirectStandardInput = $true
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true
    $running = [System.Diagnostics.Process]::Start($psi)
    try {
        Start-Sleep -Milliseconds 300
        & $install
        if (![IO.File]::Exists($exe)) { throw 'Missing executable after live replacement' }
    } finally {
        try {
            $running.StandardInput.WriteLine('/exit')
            $running.StandardInput.Close()
            if (!$running.WaitForExit(5000)) { $running.Kill() }
        } finally { $running.Dispose() }
    }
    & $install
    if (@(Get-ChildItem $env:FRABHAND_INSTALL_DIR).Count -ne 1) { throw 'Stale backup left after live replacement' }
    $keep = @('frabhand-custom.exe.old', 'frabhand.exe.old', '한글테스트.exe',
              'frabhand-pending-12345678123456781234567812345678.exe.old')
    foreach ($name in $keep) { Set-Content -LiteralPath (Join-Path $env:FRABHAND_INSTALL_DIR $name) -Value 'keep' }
    & $install
    foreach ($name in $keep) {
        if (!(Test-Path -LiteralPath (Join-Path $env:FRABHAND_INSTALL_DIR $name))) { throw "Deleted $name" }
    }
} finally {
    Remove-Item -LiteralPath $root -Force -Recurse -ErrorAction SilentlyContinue
}
