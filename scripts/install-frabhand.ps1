# Install the prebuilt Windows executable without elevation. Keep the caller's preferences unchanged.
& {
    $ErrorActionPreference = 'Stop'
    if ($PSVersionTable.PSEdition -ne 'Core' -or $PSVersionTable.PSVersion.Major -lt 7) {
        throw 'Run this installer in PowerShell 7+ (pwsh.exe). Install with: winget install --id Microsoft.PowerShell'
    }
    $arch = $env:PROCESSOR_ARCHITEW6432
    if (!$arch) { $arch = $env:PROCESSOR_ARCHITECTURE }
    if ($env:OS -ne 'Windows_NT' -or $arch -ne 'AMD64') { throw 'frabhand requires x64 Windows.' }
    $base = 'https://github.com/csjune/frabhand/releases'
    if ($env:FRABHAND_VERSION) {
        if ($env:FRABHAND_VERSION -notmatch '\A[0-9]+\.[0-9]+\.[0-9]+\z') { throw 'Use FRABHAND_VERSION=X.Y.Z.' }
        $base += "/download/frabhand-v$env:FRABHAND_VERSION"
    } else {
        $base += '/latest/download'
    }
    $asset = 'frabhand-windows-x86_64.zip'
    $dir = $env:FRABHAND_INSTALL_DIR
    if (!$dir) { $dir = Join-Path $env:LOCALAPPDATA 'Programs\frabhand' }
    $id = [guid]::NewGuid().ToString('N')
    $tmp = Join-Path ([IO.Path]::GetTempPath()) "frabhand-$id"
    $archive = Join-Path $tmp $asset
    $sums = Join-Path $tmp 'SHA256SUMS'
    $stage = Join-Path $dir "frabhand-$id.exe"
    $destination = Join-Path $dir 'frabhand.exe'
    New-Item -ItemType Directory -Path $tmp | Out-Null
    try {
        Invoke-WebRequest -UseBasicParsing -Uri "$base/SHA256SUMS" -OutFile $sums
        Invoke-WebRequest -UseBasicParsing -Uri "$base/$asset" -OutFile $archive
        $hash = (Get-FileHash -LiteralPath $archive -Algorithm SHA256).Hash
        $pattern = '\s+' + [regex]::Escape($asset) + '$'
        $entries = @(Get-Content -LiteralPath $sums | Where-Object { $_ -match $pattern })
        if ($entries.Count -ne 1 -or $entries[0] -ne "$hash  $asset") {
            throw "SHA256 verification failed for $asset."
        }
        Add-Type -AssemblyName System.IO.Compression.FileSystem
        $zip = [IO.Compression.ZipFile]::OpenRead($archive)
        try {
            [IO.Directory]::CreateDirectory($dir) | Out-Null
            [IO.Compression.ZipFileExtensions]::ExtractToFile($zip.GetEntry('frabhand.exe'), $stage)
        } finally { $zip.Dispose() }
        & $stage --version | Out-Null
        if ($LASTEXITCODE -ne 0) { throw 'Cannot run the downloaded frabhand executable.' }
        if ([IO.File]::Exists($destination)) {
            $backup = Join-Path $dir "frabhand-pending-$id.exe.old"
            try {
                try {
                    [IO.File]::Replace($stage, $destination, $backup)
                } catch {
                    if ([IO.File]::Exists($backup)) { throw }
                    [IO.File]::Move($destination, $backup)
                    [IO.File]::Move($stage, $destination)
                }
            } catch {
                if ([IO.File]::Exists($backup) -and ![IO.File]::Exists($destination)) {
                    [IO.File]::Move($backup, $destination)
                }
                throw
            }
            $retired = Join-Path $dir "frabhand-retired-$id.exe.old"
            Move-Item -LiteralPath $backup -Destination $retired -ErrorAction SilentlyContinue
        } else {
            [IO.File]::Move($stage, $destination)
        }
        # Never sweep a pending backup or a user's own .old files.
        Get-ChildItem -LiteralPath $dir -File -Force -Filter 'frabhand-retired-*.exe.old' -ErrorAction Ignore |
            Where-Object { $_.Name -cmatch '\Afrabhand-retired-[a-fA-F0-9]{32}\.exe\.old\z' -and !$_.LinkType } |
            Remove-Item -Force -ErrorAction SilentlyContinue
        Write-Host "Installed $destination"
        $norm = $dir.TrimEnd('\')
        $inPath = ($env:Path -split ';') | Where-Object { $_.Trim().TrimEnd('\') -ieq $norm }
        if (-not $inPath) { Write-Host "Add $dir to your user PATH before running frabhand." }
    } finally {
        Remove-Item -LiteralPath $tmp -Recurse -Force -ErrorAction SilentlyContinue
        Remove-Item -LiteralPath $stage -Force -ErrorAction SilentlyContinue
    }
}
