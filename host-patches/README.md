# OpenIDEA layout compatibility

Stock OpenIDEA v0.1.62 stores the native three-state editor layout by tab ID. Its plugin interface neither reports that button's selection nor lets a plugin set the default for a new tab. As a result, selecting **Editor Only** for one AXAML file does not change the default split layout of a different file.

`openidea-v0.1.62-avalonia-layout.patch` changes the host, not the plugin. For `kingxf.avalonia/preview`, it stores the most recently selected layout and uses it as the default for new tabs; existing explicit tab selections still take precedence. Other custom editors are unaffected.

From an OpenIDEA v0.1.62 source checkout you manage, run `git apply --check /path/to/openidea-v0.1.62-avalonia-layout.patch`, then `git apply /path/to/openidea-v0.1.62-avalonia-layout.patch` and rebuild that host. This patch is not applied by installing or reloading the `.oiplugin`. On an unmodified host, use **Enable live preview** to disable rendering across all AXAML files, or **Editor Only** to collapse the pane for an individual tab.

The same request (generic per plugin/editor global layout memory) is tracked upstream: https://github.com/l0ng-ai/openidea/issues/12414.
