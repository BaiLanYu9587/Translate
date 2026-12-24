#requires -Version 7.0
$ErrorActionPreference = 'Stop'
$mappedDrive = $null
$oldEnv = @{}

Push-Location -LiteralPath $PSScriptRoot
try {
    $hostInfo = & rustc -vV
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    $target = ($hostInfo | Select-String '^host: ').Line -replace '^host: '
    if ($target -notin 'x86_64-pc-windows-gnu', 'x86_64-pc-windows-msvc') {
        throw 'An x64 Windows Rust toolchain (GNU or MSVC) is required.'
    }

    $cache = Join-Path $PSScriptRoot '.cargo-target'
    $buildDir = $cache
    if ($target -eq 'x86_64-pc-windows-gnu' -and $cache -cmatch '[^\x00-\x7f]') {
        # GNU dlltool and ar cannot reliably open non-ASCII paths on Windows.
        [void][IO.Directory]::CreateDirectory($cache)
        $used = (Get-PSDrive -PSProvider FileSystem).Name
        $letter = 'Z'..'D' | Where-Object { $_ -notin $used } | Select-Object -First 1
        if (!$letter) { throw 'No free drive letter for the project-local build cache.' }
        & subst.exe "${letter}:" $cache
        if ($LASTEXITCODE -ne 0) { throw 'Could not map the project-local build cache.' }
        $mappedDrive = "${letter}:"
        $buildDir = "$mappedDrive\"
        $helper = Join-Path $PSScriptRoot 'build/gnu-linker.rs'
        $linker = "$buildDir" + 'gnu-linker.exe'
        if (!(Test-Path -LiteralPath $linker) -or
            (Get-Item -LiteralPath $helper).LastWriteTimeUtc -gt (Get-Item -LiteralPath $linker).LastWriteTimeUtc) {
            & rustc --edition 2024 -o $linker $helper
            if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
        }
        $gcc = $env:CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER
        if (!$gcc) { $gcc = 'x86_64-w64-mingw32-gcc' }
        $linkEnv = @{
            CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER = $linker
            SPACE_TRANSLATE_BUILD_GCC = $gcc
            SPACE_TRANSLATE_BUILD_ROOT = $cache
            SPACE_TRANSLATE_BUILD_ALIAS = $mappedDrive
        }
        foreach ($name in $linkEnv.Keys) {
            $oldEnv[$name] = [Environment]::GetEnvironmentVariable($name)
            [Environment]::SetEnvironmentVariable($name, $linkEnv[$name])
        }
    }
    & cargo build --locked --release --bin space-translate --target $target --target-dir $buildDir
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

    $source = Join-Path $cache "$target/release/space-translate.exe"
    $directory = [IO.Directory]::CreateDirectory((Join-Path $PSScriptRoot 'target/release')).FullName
    $exe = Join-Path $directory 'space-translate.exe'
    if (!(Test-Path -LiteralPath $exe) -or
        (Get-FileHash -LiteralPath $source).Hash -ne (Get-FileHash -LiteralPath $exe).Hash) {
        # A failed copy or replacement must leave the previously published EXE intact.
        $stage = Join-Path $directory ".space-translate.$PID.tmp"
        try {
            [IO.File]::Copy($source, $stage)
            [IO.File]::Move($stage, $exe, $true)
        } finally {
            [IO.File]::Delete($stage)
        }
    }
    Write-Output $exe
} finally {
    foreach ($name in $oldEnv.Keys) {
        [Environment]::SetEnvironmentVariable($name, $oldEnv[$name])
    }
    Pop-Location
    if ($mappedDrive) {
        & subst.exe $mappedDrive /D
        if ($LASTEXITCODE -ne 0) { throw "Could not remove temporary drive $mappedDrive" }
    }
}
