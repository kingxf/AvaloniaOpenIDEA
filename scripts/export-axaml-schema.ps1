param([Parameter(Mandatory)][string]$AvaloniaOutput)

$ErrorActionPreference = 'Stop'
$output = (Resolve-Path -LiteralPath $AvaloniaOutput).Path
foreach ($name in 'Avalonia.Base', 'Avalonia.Controls', 'Avalonia.Markup', 'Avalonia.Markup.Xaml') {
    [void][Reflection.Assembly]::LoadFrom((Join-Path $output "$name.dll"))
}

$controlNames = 'Window UserControl StackPanel Grid DockPanel WrapPanel Canvas Panel Border Button RepeatButton ToggleButton RadioButton CheckBox TextBlock TextBox AutoCompleteBox SelectableTextBlock Label Image Viewbox Path Rectangle Ellipse ScrollViewer ContentControl ContentPresenter ItemsControl ListBox ListBoxItem ComboBox ComboBoxItem TabControl TabItem Expander Slider ProgressBar ToggleSwitch NumericUpDown Separator SplitView TreeView TreeViewItem Menu MenuItem ToolTip UniformGrid VirtualizingStackPanel' -split ' '
$assembly = [Reflection.Assembly]::LoadFrom((Join-Path $output 'Avalonia.Controls.dll'))
$controls = $assembly.GetExportedTypes() | Where-Object { $_.Name -cin $controlNames } | Sort-Object Name
$schema = [ordered]@{}
foreach ($control in $controls) {
    $members = [ordered]@{}
    foreach ($property in ($control.GetProperties() | Sort-Object Name -Unique)) {
        $type = [Nullable]::GetUnderlyingType($property.PropertyType) ?? $property.PropertyType
        $members[$property.Name] = if ($type.IsEnum -and -not $type.IsDefined([FlagsAttribute], $false)) {
            [Enum]::GetNames($type) -join '|'
        } elseif ($type -eq [bool]) {
            'True|False'
        } elseif ($type -eq [double] -or $type -eq [single] -or $type -eq [decimal]) {
            '#number'
        } elseif ($type -eq [int]) {
            '#integer'
        } else {
            ''
        }
    }
    foreach ($event in ($control.GetEvents() | Sort-Object Name -Unique)) {
        $invoke = $event.EventHandlerType.GetMethod('Invoke')
        $parameters = $invoke.GetParameters()
        $argument = if ($invoke.ReturnType -eq [void] -and $parameters.Length -eq 2 -and
            $parameters[0].ParameterType -eq [object] -and $parameters[1].ParameterType.FullName -match '^[\w.]+$') {
            $parameters[1].ParameterType.FullName
        } else { '' }
        $members[$event.Name] = "#event:$argument"
    }
    $schema[$control.Name] = $members
}
$lines = foreach ($entry in $schema.GetEnumerator()) {
    '"' + $entry.Key + '":' + (ConvertTo-Json -InputObject $entry.Value -Compress)
}
$schemaPath = Join-Path $PSScriptRoot '../plugin/src/axaml-schema.json'
[IO.File]::WriteAllText($schemaPath, "{`n" + ($lines -join ",`n") + "`n}`n", [Text.UTF8Encoding]::new($false))
