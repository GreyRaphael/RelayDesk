param(
    [string]$Proxy = "",
    [switch]$SkipVcpkg
)

$ErrorActionPreference = "Stop"
Set-StrictMode -Version Latest

# Keep system responsive on low-power CPUs.
[System.Diagnostics.Process]::GetCurrentProcess().PriorityClass = "BelowNormal"
$env:VCPKG_MAX_CONCURRENCY = "2"

$ScriptDir = Split-Path -Parent $MyInvocation.MyCommand.Path
$BuildDir = Join-Path $ScriptDir ".build"
$OverlayRoot = Join-Path $BuildDir "overlay"
$OverlayFfmpeg = Join-Path $OverlayRoot "ffmpeg"
$OutDir = Join-Path $ScriptDir "out"
$OutDll = Join-Path $OutDir "relaydesk_ffdec.dll"
$Triplet = "x64-windows-static-md-release"

$VcpkgRoot = $env:VCPKG_ROOT
if (-not $VcpkgRoot -or -not (Test-Path $VcpkgRoot)) {
    throw "VCPKG_ROOT is not set or does not exist: '$VcpkgRoot'"
}

if ($Proxy) {
    $env:HTTP_PROXY = $Proxy
    $env:HTTPS_PROXY = $Proxy
    $env:http_proxy = $Proxy
    $env:https_proxy = $Proxy
}

New-Item -ItemType Directory -Force -Path $BuildDir, $OutDir | Out-Null

if (-not $SkipVcpkg) {
    $downloadsDir = Join-Path $VcpkgRoot "downloads"
    if (Test-Path $downloadsDir) {
        Get-ChildItem $downloadsDir -Filter "*.part" -ErrorAction SilentlyContinue | ForEach-Object {
            Write-Host "Removing incomplete download: $($_.Name)"
            Remove-Item $_.FullName -Force
        }
    }

    $srcPort = Join-Path $VcpkgRoot "ports\ffmpeg"
    if (-not (Test-Path $srcPort)) {
        throw "vcpkg ffmpeg port not found at '$srcPort'"
    }

    if (Test-Path $OverlayFfmpeg) {
        Remove-Item $OverlayFfmpeg -Recurse -Force
    }
    New-Item -ItemType Directory -Force -Path $OverlayRoot | Out-Null
    Copy-Item $srcPort -Destination $OverlayFfmpeg -Recurse -Force

    $portfilePath = Join-Path $OverlayFfmpeg "portfile.cmake"
    $portfile = Get-Content $portfilePath -Raw -Encoding UTF8
    $needle = 'string(APPEND OPTIONS " --target-os=win32 --enable-w32threads --enable-d3d11va --enable-d3d12va --enable-dxva2 --enable-mediafoundation")'
    if (-not $portfile.Contains($needle)) {
        throw "Expected Windows configure line not found in ffmpeg portfile.cmake; check vcpkg version."
    }
    $replacement = 'string(APPEND OPTIONS " --target-os=win32 --enable-w32threads --enable-d3d11va --enable-dxva2 --disable-d3d12va --disable-mediafoundation --disable-programs --disable-network --disable-everything --enable-decoder=h264,hevc --enable-hwaccel=h264_d3d11va,h264_d3d11va2,hevc_d3d11va,hevc_d3d11va2,h264_dxva2,hevc_dxva2")'
    $portfile = $portfile.Replace($needle, $replacement)
    [System.IO.File]::WriteAllText($portfilePath, $portfile, (New-Object System.Text.UTF8Encoding($false)))

    Write-Host "Building minimal static FFmpeg via vcpkg (VCPKG_MAX_CONCURRENCY=$env:VCPKG_MAX_CONCURRENCY, BelowNormal priority)..."
    & (Join-Path $VcpkgRoot "vcpkg.exe") install "ffmpeg[core,avcodec]:$Triplet" `
        "--overlay-ports=$OverlayRoot" `
        --clean-buildtrees-after-build `
        --clean-packages-after-build
    if ($LASTEXITCODE -ne 0) {
        throw "vcpkg install failed with exit code $LASTEXITCODE"
    }
}

$Installed = Join-Path $VcpkgRoot "installed\$Triplet"
$IncDir = Join-Path $Installed "include"
$LibDir = Join-Path $Installed "lib"
if (-not (Test-Path (Join-Path $LibDir "avcodec.lib")) -or -not (Test-Path (Join-Path $LibDir "avutil.lib"))) {
    throw "Expected static libraries avcodec.lib and avutil.lib not found under '$LibDir'"
}

$vswhere = "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe"
if (-not (Test-Path $vswhere)) {
    throw "vswhere.exe not found at '$vswhere'"
}
$vsPath = (& $vswhere -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath | Select-Object -First 1)
if (-not $vsPath) {
    throw "Visual Studio with MSVC x64 tools not found"
}
$vcvars = Join-Path $vsPath "VC\Auxiliary\Build\vcvars64.bat"
if (-not (Test-Path $vcvars)) {
    throw "vcvars64.bat not found at '$vcvars'"
}

# Collect any transitive Windows system libs listed in pkgconfig (fallback to known set).
$extraLibs = @("d3d11.lib", "dxgi.lib", "dxva2.lib", "ole32.lib", "bcrypt.lib", "user32.lib", "uuid.lib", "strmiids.lib", "mfuuid.lib", "advapi32.lib")
$pcDir = Join-Path $LibDir "pkgconfig"
if (Test-Path $pcDir) {
    Write-Host "Inspecting pkg-config private libs:"
    Get-ChildItem $pcDir -Filter "*.pc" | ForEach-Object {
        $line = Select-String -Path $_.FullName -Pattern "^Libs\.private:" | Select-Object -First 1
        if ($line) { Write-Host "  $($_.Name): $($line.Line)" }
    }
}

$objFile = Join-Path $BuildDir "ffdec.obj"
$libArgs = ($extraLibs | ForEach-Object { "`"$_`"" }) -join " "
$buildCmd = Join-Path $BuildDir "link_ffdec.cmd"
@(
    "@echo off"
    "call `"$vcvars`" >nul"
    "if errorlevel 1 exit /b 1"
    "cl.exe /nologo /utf-8 /O2 /MD /LD /W3 /I`"$IncDir`" `"$(Join-Path $ScriptDir 'ffdec.c')`" /Fo`"$objFile`" /Fe`"$OutDll`" /link /DEF:`"$(Join-Path $ScriptDir 'ffdec.def')`" /OPT:REF /OPT:ICF /LIBPATH:`"$LibDir`" avcodec.lib avutil.lib $libArgs"
    "if errorlevel 1 exit /b %errorlevel%"
    "echo."
    "echo === DLL Exports ==="
    "dumpbin /nologo /exports `"$OutDll`""
    "echo."
    "echo === DLL Dependents ==="
    "dumpbin /nologo /dependents `"$OutDll`""
) | Set-Content -Path $buildCmd -Encoding ASCII

Write-Host "Compiling relaydesk_ffdec.dll..."
cmd.exe /d /c "`"$buildCmd`""
if ($LASTEXITCODE -ne 0) {
    throw "cl.exe failed with exit code $LASTEXITCODE"
}

# Clean import lib / exp side artifacts next to the DLL.
Remove-Item (Join-Path $OutDir "relaydesk_ffdec.lib"), (Join-Path $OutDir "relaydesk_ffdec.exp") -ErrorAction SilentlyContinue

$item = Get-Item $OutDll
$sizeMb = [math]::Round($item.Length / 1MB, 2)
$hash = (Get-FileHash -Path $OutDll -Algorithm SHA256).Hash
Write-Host "`n=== Output Summary ==="
Write-Host "Path:   $OutDll"
Write-Host "Size:   $($item.Length) bytes ($sizeMb MB)"
Write-Host "SHA256: $hash"
