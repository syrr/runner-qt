# Build libghostty-vt 1.0.2 as a static library for x86_64-windows-msvc.
# Downloads the official source + deps tarballs and Zig 0.17.0, verifies
# sha256 for all three, and builds with the search/selection/input_encode
# features enabled. Output: build/ghostty-vt/lib/ghostty-vt-static.lib
# (headers are vendored under vendor/libghostty-vt/include).
# Idempotent: exits early when the static lib already exists (CI cache).
$ErrorActionPreference = "Stop"

$root = Split-Path -Parent $PSScriptRoot
$work = Join-Path $root "build\ghostty-vt"
$lib = Join-Path $work "lib\ghostty-vt-static.lib"
if (Test-Path $lib) {
    Write-Host "libghostty-vt already built: $lib"
    exit 0
}
New-Item -ItemType Directory -Force $work | Out-Null

function Get-Verified($url, $sha256, $dest) {
    if (-not (Test-Path $dest)) {
        Write-Host "Downloading $url"
        Invoke-WebRequest -Uri $url -OutFile $dest
    }
    $actual = (Get-FileHash -Algorithm SHA256 $dest).Hash.ToLower()
    if ($actual -ne $sha256) {
        throw "sha256 mismatch for $dest`n  expected $sha256`n  actual   $actual"
    }
}

$srcTar = Join-Path $work "libghostty-vt-1.0.2.tar.gz"
$depsTar = Join-Path $work "libghostty-vt-1.0.2-deps.tar.gz"
$zigZip = Join-Path $work "zig-x86_64-windows-0.17.0.zip"
Get-Verified "https://release.files.ghostty.org/libghostty-vt/1.0.2/libghostty-vt-1.0.2.tar.gz" `
    "1dcafa8a3357f3a6bbf4f2696e61de611400c5469518716793dfffd35f008b3e" $srcTar
Get-Verified "https://release.files.ghostty.org/libghostty-vt/1.0.2/libghostty-vt-1.0.2-deps.tar.gz" `
    "c56156dbea82fdf71f13bf0d704cdf4393b6a04208d7f9691e0d7f60c7f9ca4d" $depsTar
Get-Verified "https://ziglang.org/download/0.17.0/zig-x86_64-windows-0.17.0.zip" `
    "b5663f69581dcf391293fbf16c06cb80d81d806545ce618b4d0bab7f0eb8c428" $zigZip

Push-Location $work
try {
    # GNU tar treats a Windows drive letter as a remote host.
    foreach ($archive in @($srcTar, $depsTar)) {
        $name = Split-Path $archive -Leaf
        if (-not (Test-Path ($name -replace '\.tar\.gz$', ''))) {
            tar -xzf $name
            if ($LASTEXITCODE -ne 0) { throw "Cannot unpack $name" }
        }
    }
    if (-not (Test-Path "zig-x86_64-windows-0.17.0")) {
        Expand-Archive -Path $zigZip -DestinationPath $work
    }
} finally { Pop-Location }

$zig = Join-Path $work "zig-x86_64-windows-0.17.0\zig.exe"
$env:ZIG_GLOBAL_CACHE_DIR = Join-Path $work "zig-global-cache"
Push-Location (Join-Path $work "libghostty-vt-1.0.2")
try {
    # Quote every -D arg: PowerShell would otherwise split
    # -Dversion-string=1.0.2 at the dot.
    & $zig build `
        "-Demit-lib-vt" `
        "-Demit-xcframework=false" `
        "-Doptimize=ReleaseFast" `
        "-Dtarget=x86_64-windows-msvc" `
        "-Dversion-string=1.0.2" `
        "-Dvt-features=+search,+selection,+input_encode,+kitty_graphics" `
        --prefix $work `
        --cache-dir (Join-Path $work "zig-cache") `
        --system (Join-Path $work "libghostty-vt-1.0.2-deps")
    if ($LASTEXITCODE -ne 0) { throw "zig build of libghostty-vt failed ($LASTEXITCODE)" }
} finally { Pop-Location }

if (-not (Test-Path $lib)) { throw "expected static lib missing: $lib" }

# Zig bundles LLVM compiler_rt.obj; Rust's compiler_builtins defines
# the same weak helpers (__extendhfsf2, ...) and MSVC link.exe
# rejects the conflicting weak-extern defaults (LNK1227, which
# /FORCE:MULTIPLE does not override). Drop compiler_rt.obj: the
# Rust core linked into the same exe provides these helpers.
$members = & lib.exe /nologo /LIST $lib
Write-Host "ghostty-vt-static.lib members:"
$members | ForEach-Object { Write-Host "  $_" }
foreach ($member in $members) {
    if ($member -match 'compiler_rt\.obj$') {
        & lib.exe /nologo "/REMOVE:$member" "/OUT:$lib" $lib
        if ($LASTEXITCODE -ne 0) {
            throw "lib.exe /REMOVE:$member failed"
        }
        Write-Host "removed $member"
    }
}
Write-Host "libghostty-vt built: $lib"
