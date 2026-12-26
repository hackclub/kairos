# Installs Kairos for the current user: irm https://kairos.hackclub.com/install.ps1 | iex
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$tmp = Join-Path ([IO.Path]::GetTempPath()) ('kairos-' + [guid]::NewGuid().ToString('N'))
try {
    [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
    $server = 'https://kairos.hackclub.com'
    if ($env:KAIROS_SERVER) { $server = $env:KAIROS_SERVER.TrimEnd('/') }
    if ($env:PROCESSOR_ARCHITECTURE -eq 'x86' -and -not $env:PROCESSOR_ARCHITEW6432) {
        throw 'Kairos needs a 64-bit version of Windows.'
    }
    # Windows on ARM runs the x64 build through emulation.
    $target = 'windows-x86_64'

    New-Item -ItemType Directory -Path $tmp | Out-Null
    Write-Host 'Looking up the latest Kairos...'
    $curl = Get-Command curl.exe -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1
    $manifestFile = Join-Path $tmp 'manifest.json'
    try {
        if ($curl) {
            & $curl.Source -fsL --compressed -o $manifestFile "$server/download/latest/manifest.json"
            if ($LASTEXITCODE -ne 0) { throw 'curl failed' }
        } else {
            Invoke-WebRequest -UseBasicParsing -Uri "$server/download/latest/manifest.json" -OutFile $manifestFile
        }
    } catch {
        throw "Kairos could not reach $server. Check your internet connection and try again."
    }
    $manifest = Get-Content -Raw $manifestFile | ConvertFrom-Json
    $version = $manifest.version
    if ($version -notmatch '^\d+\.\d+\.\d+') { throw "the download list from $server looks broken. Try again in a few minutes." }
    $files = $manifest.targets.$target.files
    if (-not $files) { throw "Kairos $version has no download for $target." }

    Write-Host "Downloading Kairos $version for $target..."
    # curl.exe (part of Windows since 2018) takes the compressed download, less than half the size.
    $names = @('kairos.exe', 'kairosd.exe')
    foreach ($name in $names) {
        if (-not $files.$name) { throw "Kairos $version has no $name for $target." }
    }
    $app = 'kairos-app.exe'
    if ($files.$app) { $names += $app }
    # curl 7.66 and later fetches them all at once. A file it didn't bring whole is fetched again below.
    $parallel = $false
    if ($curl) {
        try { $parallel = [version](((& $curl.Source --version)[0] -split ' ')[1]) -ge [version]'7.66.0' } catch {}
    }
    if ($parallel) {
        $pairs = foreach ($name in $names) { '-o'; (Join-Path $tmp $name); "$server/download/$version/$target/$name" }
        & $curl.Source -fsL --compressed --parallel @pairs
    }
    foreach ($name in $names) {
        $info = $files.$name
        $file = Join-Path $tmp $name
        $url = "$server/download/$version/$target/$name"
        try {
            try {
                $got = (Test-Path $file) -and (Get-Item $file).Length -eq [int64]$info.size
                if (-not $got -and $curl) {
                    & $curl.Source -fsL --compressed -o $file $url
                    $got = $LASTEXITCODE -eq 0
                }
                if (-not $got) { Invoke-WebRequest -UseBasicParsing -Uri $url -OutFile $file }
            } catch {
                throw "$name could not be downloaded. Try again in a few minutes."
            }
            if ((Get-Item $file).Length -ne [int64]$info.size) {
                throw "the downloaded $name is incomplete, so nothing was installed. Try again."
            }
            if ((Get-FileHash -Algorithm SHA256 -Path $file).Hash -ne $info.sha256) {
                throw "the downloaded $name does not match its checksum, so nothing was installed."
            }
        } catch {
            # Kairos installs without the app, and gets it later by itself.
            if ($name -ne $app) { throw }
            if (Test-Path $file) { Remove-Item -Force $file }
        }
    }

    & (Join-Path $tmp 'kairos.exe') install --server $server
    if ($LASTEXITCODE -ne 0) { throw 'the install did not finish.' }
    $kairosDir = Join-Path $env:LOCALAPPDATA 'Programs\Kairos'
    if (($env:Path -split ';').TrimEnd('\') -notcontains $kairosDir) { $env:Path = $env:Path.TrimEnd(';') + ';' + $kairosDir }
} catch {
    Write-Host "Sorry, $($_.Exception.Message)" -ForegroundColor Red
} finally {
    if (Test-Path $tmp) { Remove-Item -Recurse -Force $tmp -ErrorAction SilentlyContinue }
}
