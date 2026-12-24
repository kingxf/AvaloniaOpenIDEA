param(
    [Parameter(Mandatory)][string]$AvaloniaOutput,
    [string]$Output = (Join-Path $PSScriptRoot '../plugin/src/axaml-schema.json')
)

$ErrorActionPreference = 'Stop'
$project = Join-Path $PSScriptRoot '../tools/AvaloniaSchemaExporter'
dotnet run --project $project -c Release -- $AvaloniaOutput $Output
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
