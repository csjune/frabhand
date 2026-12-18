# Install the prebuilt Windows executable without elevation. Keep the caller's preferences unchanged.
& {
    $ErrorActionPreference = 'Stop'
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
            [IO.File]::Replace($stage, $destination, "$stage.bak")
            Remove-Item -LiteralPath "$stage.bak"
        } else {
            [IO.File]::Move($stage, $destination)
        }
        Write-Host "Installed $destination"
        if ($dir -notin ($env:Path -split ';')) { Write-Host "Add $dir to your user PATH before running frabhand." }
    } finally {
        Remove-Item -LiteralPath $tmp -Recurse -Force -ErrorAction SilentlyContinue
        Remove-Item -LiteralPath $stage -Force -ErrorAction SilentlyContinue
    }
}
