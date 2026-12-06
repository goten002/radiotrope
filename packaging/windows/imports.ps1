<#
.SYNOPSIS
  The DLLs a Windows program imports, and the check that none is Media
  Foundation's.

.DESCRIPTION
  Dot-sourced by stage.ps1 and by CI. Run on its own, it checks the exes
  given and fails if one imports Media Foundation:

    packaging\windows\imports.ps1 target\debug\radiotrope.exe target\debug\radiotrope-cli.exe

  The programs load Media Foundation at run time. An exe that imports
  mfplat.dll would not start at all on Windows N without the Media Feature
  Pack, where there is no such DLL.
#>
param([string[]] $Exe = @())
$ErrorActionPreference = 'Stop'

# The DLLs that only Windows with Media Foundation has: mfplat.dll, mf.dll,
# mfreadwrite.dll and the rest of the mf* family, the renderer and the
# decoder itself (as the engine's own test has it, in mediafoundation/sys.rs)
$MediaFoundationDlls = '^(mf[a-z0-9]*|evr|msauddecmft)\.dll$'

# A tool that lists a PE file's imported DLLs: llvm-readobj (both runner
# images have LLVM), or dumpbin from Visual Studio
function Get-Imports([string] $Path) {
    $readobj = (Get-Command llvm-readobj -ErrorAction SilentlyContinue).Source
    if (-not $readobj -and (Test-Path "$env:ProgramFiles\LLVM\bin\llvm-readobj.exe")) {
        $readobj = "$env:ProgramFiles\LLVM\bin\llvm-readobj.exe"
    }
    if ($readobj) {
        # (Delay-loaded DLLs are listed too)
        return (& $readobj --coff-imports $Path | Select-String '^\s*Name:\s*(\S+\.dll)' |
                ForEach-Object { $_.Matches[0].Groups[1].Value })
    }
    $vswhere = "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe"
    $dumpbin = & $vswhere -latest -products * -find 'VC\Tools\MSVC\**\bin\Host*\*\dumpbin.exe' | Select-Object -First 1
    if (-not $dumpbin) { throw 'Neither llvm-readobj nor dumpbin was found' }
    return (& $dumpbin /dependents $Path | Select-String '^\s+(\S+\.dll)\s*$' |
            ForEach-Object { $_.Matches[0].Groups[1].Value })
}

# Fails if the program at $Path imports a Media Foundation DLL. No imports
# at all is a failure too: every program has some, so the tool didn't read
# the file, and the check would pass on nothing.
function Assert-NoMediaFoundation([string] $Path, [string[]] $Imports = (Get-Imports $Path)) {
    if (-not (Test-Path -LiteralPath $Path)) { throw "$Path is missing" }
    if (-not $Imports) { throw "No imports were read from $Path" }
    $mf = @($Imports | Where-Object { $_ -match $MediaFoundationDlls })
    if ($mf) {
        throw "$(Split-Path -Leaf $Path) imports Media Foundation ($($mf -join ', ')): it must load it at run time, or Windows N won't start it"
    }
}

foreach ($path in $Exe) {
    $imports = @(Get-Imports $path)
    Write-Host "$(Split-Path -Leaf $path) imports: $($imports -join ', ')"
    Assert-NoMediaFoundation $path $imports
}
