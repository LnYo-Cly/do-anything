param([switch]$Test)

$ErrorActionPreference = 'Stop'
$compiler = Join-Path $env:SystemRoot 'Microsoft.NET\Framework64\v4.0.30319\csc.exe'
if (-not (Test-Path -LiteralPath $compiler -PathType Leaf)) {
    throw 'The Windows x64 .NET Framework C# compiler is required.'
}
$out = Join-Path $PSScriptRoot 'bin'
[void][IO.Directory]::CreateDirectory($out)
$inputs = @('Adapter.cs', 'Windows.cs', 'Wire.cs') | ForEach-Object { Join-Path $PSScriptRoot $_ }
$entry = 'Adapter'
# The plugin inherits JSON-RPC pipes; it must not open a console window when da has none.
$target = 'winexe'
$exe = Join-Path $out 'da-cua-plugin.exe'
if ($Test) {
    $entry = 'ContractTests'
    $target = 'exe'
    $exe = Join-Path $out 'contract-tests.exe'
    $inputs += Join-Path $PSScriptRoot 'tests\ContractTests.cs'
}
& $compiler /nologo /utf8output "/target:$target" /platform:x64 /warnaserror+ /r:System.Web.Extensions.dll "/main:$entry" "/out:$exe" @inputs
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
if ($Test) {
    & $exe
    exit $LASTEXITCODE
}
Write-Output $exe
