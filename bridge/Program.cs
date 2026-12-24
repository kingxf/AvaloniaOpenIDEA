// AvaloniaPreviewBridge — the "IDE side" of Avalonia's remote previewer protocol.
//
// It listens on a loopback TCP port, launches Avalonia's bundled
// Avalonia.Designer.HostApp against the user's compiled application, sends it
// the XAML text and receives rendered frames. Frames are written as PNG files
// into the session directory; progress is reported to the OpenIDEA plugin as
// JSON lines on stdout.
//
// Protocol notes: this mirrors the handshake used by the open-source
// AvaloniaRider plugin (MIT, https://github.com/ForNeVeR/AvaloniaRider).

using System.Diagnostics;
using System.Globalization;
using System.IO.Compression;
using System.Net;
using System.Net.Sockets;
using System.Text;
using System.Text.Json;
using System.Text.RegularExpressions;
using System.Xml;
using System.Xml.Linq;
using Avalonia.Remote.Protocol;
using Avalonia.Remote.Protocol.Designer;
using Avalonia.Remote.Protocol.Input;
using Avalonia.Remote.Protocol.Viewport;
using ProtocolKey = Avalonia.Remote.Protocol.Input.Key;
using ProtocolMouseButton = Avalonia.Remote.Protocol.Input.MouseButton;
using ProtocolPixelFormat = Avalonia.Remote.Protocol.Viewport.PixelFormat;

namespace AvaloniaPreviewBridge;

internal static class Program
{
    private static readonly object OutLock = new();
    private static readonly object SendLock = new();
    private static readonly object UpdateLock = new();

    private static string _appPath = "";
    private static string _xamlAssembly = "";
    private static string _projectDir = "";
    private static string _sessionDir = "";
    private static string _xamlProjectPath = "";
    private static string _framePath = "";
    private static string? _snapshotDir;
    private static IAvaloniaRemoteTransportConnection? _connection;
    private static BsonTcpTransport? _transport;
    private static Process? _host;
    private static string _hostAppPath = "";
    private static bool _shimRetryUsed;
    private static string _currentXaml = "";
    private static int _frameSeq;
    private static readonly StringBuilder HostErrorTail = new();
    private static string _relXamlPath = "";
    private static string _xamlPath = "";
    private static bool _designerReady;
    private static bool _hasDocument;
    private static bool _frameReady;
    private static bool _designSafe;
    /// <summary>HostApp runs the design-only shim Application because the real App.Initialize crashed.</summary>
    private static bool _designHostShim;
    private static string? _skippedDesignContextType;
    private static double _viewportWidth = -1;
    private static double _viewportHeight = -1;
    // Bumped for every UpdateXaml, so a scheduled repaint belongs to the latest load.
    private static int _loadSerial;

    // Avalonia's runtime XAML compiler instantiates the x:Class type through its
    // parameterless constructor. Views that use DI constructors make XamlX emit
    // `newobj` without arguments, which surfaces as:
    //   "Error during IL verification: Stack underflow at 0000: newobj".
    // A design preview does not need the code-behind type, so on that specific
    // failure we retry with a copy that omits x:Class and event handlers.
    private static readonly Regex EventHandlerAttribute = new(
        @"^(?:Loaded|Unloaded|Initialized|AttachedToVisualTree|DetachedFromVisualTree|" +
        @"Click|DoubleClick|Tapped|DoubleTapped|RightTapped|Holding|" +
        @"PointerPressed|PointerReleased|PointerMoved|PointerEntered|PointerExited|" +
        @"PointerWheelChanged|PointerCaptureLost|KeyDown|KeyUp|TextInput|" +
        @"GotFocus|LostFocus|SelectionChanged|TextChanged|ValueChanged|" +
        @"Checked|Unchecked|IsCheckedChanged|Closing|Closed|Opened|" +
        @"Activated|Deactivated|Resized|WindowStateChanged|PropertyChanged|" +
        @"DataContextChanged|SizeChanged|LayoutUpdated|ScrollChanged|" +
        @"Drop|DragEnter|DragLeave|DragOver|DragDrop|" +
        @"GotMouseCapture|LostMouseCapture|MouseEnter|MouseLeave|MouseMove|MouseDown|MouseUp)$",
        RegexOptions.Compiled);

    private static readonly Regex MissingPublicConstructor = new(
        @"Unable to find public constructor for type\s+(?<type>[^\s(]+)\s*\(\s*\)",
        RegexOptions.Compiled | RegexOptions.IgnoreCase);

    private static bool TryCreateDesignSafeXaml(string xaml, out string result)
    {
        result = xaml;
        XDocument document;
        try { document = XDocument.Parse(xaml, LoadOptions.PreserveWhitespace); }
        catch (XmlException) { return false; }
        if (document.Root is not { } root) return false;

        var classAttribute = root.Attribute(XName.Get("Class", "http://schemas.microsoft.com/winfx/2006/xaml"));
        var baseName = PreviewRootType.FindConstructibleBase(root.Name, _xamlAssembly);
        if (classAttribute is null && baseName is null) return false;
        classAttribute?.Remove();
        if (baseName is not null)
        {
            var propertyOwner = root.Name;
            var prefix = "previewBase";
            while (root.GetNamespaceOfPrefix(prefix) is not null) prefix += "_";
            root.SetAttributeValue(XNamespace.Xmlns + prefix, baseName.NamespaceName);
            foreach (var child in root.Elements().Where(child => child.Name.Namespace == propertyOwner.Namespace &&
                child.Name.LocalName.StartsWith(propertyOwner.LocalName + ".", StringComparison.Ordinal)))
                child.Name = baseName.Namespace + (baseName.LocalName + child.Name.LocalName[propertyOwner.LocalName.Length..]);
            root.Name = baseName;
        }
        foreach (var handler in root.DescendantsAndSelf().Attributes().Where(attribute =>
            attribute.Name.Namespace == XNamespace.None && EventHandlerAttribute.IsMatch(attribute.Name.LocalName) &&
            !attribute.Value.TrimStart().StartsWith('{')).ToArray())
            handler.Remove();
        result = document.ToString(SaveOptions.DisableFormatting);
        Log("design-safe preview: using the markup without its code-behind constructor and event handlers");
        return true;
    }

    private static bool IsConstructorUnderflow(string? error) =>
        error is not null &&
        error.Contains("IL verification", StringComparison.OrdinalIgnoreCase) &&
        error.Contains("newobj", StringComparison.OrdinalIgnoreCase) &&
        error.Contains("Stack underflow", StringComparison.OrdinalIgnoreCase);

    private static bool TryRemoveDesignDataContext(string xaml, string qualifiedName, int? line, out string result)
    {
        result = xaml;
        var parts = qualifiedName.Split(':', 2);
        var fullName = parts[^1];
        var assembly = parts.Length == 2 ? parts[0] : null;
        var separator = fullName.LastIndexOf('.');
        if (separator < 0) return false;

        XDocument document;
        try
        {
            document = XDocument.Parse(xaml, LoadOptions.PreserveWhitespace | LoadOptions.SetLineInfo);
        }
        catch (XmlException)
        {
            return false;
        }

        var clrNamespace = fullName[..separator];
        var typeName = fullName[(separator + 1)..];
        var candidates = document.Descendants().Where(element =>
            element.Name.LocalName == typeName &&
            (element.Name.NamespaceName == "using:" + clrNamespace ||
             element.Name.NamespaceName == "clr-namespace:" + clrNamespace ||
             (assembly is not null && element.Name.NamespaceName == $"clr-namespace:{clrNamespace};assembly={assembly}")));
        var allCandidates = candidates.ToArray();
        var lineMatches = line is > 0
            ? allCandidates.Where(element => ((IXmlLineInfo)element).LineNumber == line).Take(2).ToArray()
            : Array.Empty<XElement>();
        var matching = lineMatches.Length == 1 ? lineMatches : allCandidates.Take(2).ToArray();
        if (matching.Length != 1) return false;

        var context = matching[0].Parent;
        if (context is null ||
            (context.Name != XName.Get("Design.DataContext", "https://github.com/avaloniaui") &&
             context.Name != XName.Get("DataContext", "http://schemas.microsoft.com/expression/blend/2008")))
            return false;

        context.ReplaceWith(new XText(new string('\n', context.ToString(SaveOptions.DisableFormatting).Count(character => character == '\n'))));
        result = document.ToString(SaveOptions.DisableFormatting);
        return true;
    }

    private static void Emit(object payload)
    {
        var json = JsonSerializer.Serialize(payload);
        lock (OutLock)
        {
            Console.Out.WriteLine(json);
            Console.Out.Flush();
        }
    }

    private static void Log(string message) => Emit(new { type = "log", message });

    private static int Main(string[] args)
    {
        // The plugin talks to us with UTF-8 JSON lines on stdin/stdout. On Windows
        // Console.In otherwise uses the OEM code page, which turns a UTF-8 BOM
        // into "ï»¿" and corrupts non-ASCII XAML text. Some Unix consoles reject
        // changing the encodings; there UTF-8 is already the default.
        try
        {
            Console.InputEncoding = new UTF8Encoding(false);
            Console.OutputEncoding = new UTF8Encoding(false);
        }
        catch (Exception)
        {
            // Keep the platform default encoding.
        }

        string? hostApp = null;
        var width = 900.0;
        var height = 640.0;
        for (var i = 0; i < args.Length; i++)
        {
            string? Next() => i + 1 < args.Length ? args[++i] : null;
            switch (args[i])
            {
                case "--host-app": hostApp = Next(); break;
                case "--app": _appPath = Next() ?? ""; break;
                case "--xaml-assembly": _xamlAssembly = Next() ?? ""; break;
                case "--project-dir": _projectDir = Next() ?? ""; break;
                case "--session-dir": _sessionDir = Next() ?? ""; break;
                case "--xaml": _xamlPath = Next() ?? ""; break;
                case "--xaml-rel": _xamlProjectPath = Next() ?? ""; break;
                case "--width": width = double.Parse(Next() ?? "900"); break;
                case "--height": height = double.Parse(Next() ?? "640"); break;
            }
        }

        if (hostApp is null || _appPath.Length == 0 || _xamlPath.Length == 0 || _sessionDir.Length == 0)
        {
            Emit(new { type = "fatal", message = "usage: AvaloniaPreviewBridge --host-app <dll> --app <dll> --xaml <file> --project-dir <dir> --session-dir <dir>" });
            return 2;
        }

        try
        {
            Directory.CreateDirectory(_sessionDir);
            _framePath = Path.Combine(_sessionDir, "frame.png");
            _relXamlPath = Path.GetRelativePath(_projectDir, _xamlPath).Replace('\\', '/');
            if (_xamlProjectPath.Length == 0)
                _xamlProjectPath = "/" + _relXamlPath;
            _appPath = ResolveToolPath(_appPath, _projectDir);
            _xamlAssembly = _xamlAssembly.Length == 0 ? _appPath : ResolveToolPath(_xamlAssembly, _projectDir);
            hostApp = ResolveToolPath(hostApp, _projectDir);
            if (!File.Exists(hostApp))
            {
                Emit(new { type = "fatal", message = $"Avalonia designer previewer not found: {hostApp}" });
                return 2;
            }
            if (!File.Exists(_appPath))
            {
                Emit(new { type = "fatal", message = $"Compiled application not found: {_appPath}" });
                return 2;
            }
            if (!File.Exists(_xamlAssembly))
            {
                Emit(new { type = "fatal", message = $"The startup project's output does not contain the AXAML assembly: {_xamlAssembly}" });
                return 2;
            }

            if (OperatingSystem.IsWindows())
                hostApp = UseOutputSnapshot(hostApp);
            _hostAppPath = hostApp;

            var port = FreePort();
            Listen(port);

            StartHost(hostApp, port, useShim: false);

            // stdin protocol from the plugin: one JSON object per line.
            string? line;
            while ((line = Console.In.ReadLine()) is not null)
            {
                if (string.IsNullOrWhiteSpace(line)) continue;
                try
                {
                    using var doc = JsonDocument.Parse(line);
                    var op = doc.RootElement.TryGetProperty("op", out var opEl) ? opEl.GetString() : null;
                    switch (op)
                    {
                        case "update":
                            if (doc.RootElement.TryGetProperty("xaml", out var xamlEl) && xamlEl.GetString() is { } xaml)
                            {
                                lock (UpdateLock)
                                {
                                    _currentXaml = xaml.TrimStart('\uFEFF');
                                    _hasDocument = true;
                                    _designSafe = false;
                                    _skippedDesignContextType = null;
                                    if (doc.RootElement.TryGetProperty("skipDesignContext", out var skip) && skip.ValueKind == JsonValueKind.String &&
                                        skip.GetString() is { Length: > 0 } typeName &&
                                        TryRemoveDesignDataContext(_currentXaml, typeName, null, out var withoutDesignDataContext))
                                    {
                                        _currentXaml = withoutDesignDataContext;
                                        _skippedDesignContextType = typeName;
                                    }
                                    if (doc.RootElement.TryGetProperty("xamlRel", out var relEl) && relEl.GetString() is { Length: > 0 } rel)
                                        _xamlProjectPath = rel.StartsWith('/') ? rel : "/" + rel;
                                    SendUpdate();
                                }
                            }
                            break;
                        case "resize":
                            if (doc.RootElement.TryGetProperty("width", out var wEl) && doc.RootElement.TryGetProperty("height", out var hEl))
                                SendViewport(wEl.GetDouble(), hEl.GetDouble());
                            break;
                        case "input":
                            HandleInput(doc.RootElement);
                            break;
                        case "quit":
                            return 0;
                    }
                }
                catch (Exception ex)
                {
                    Log("bad stdin message: " + ex.Message);
                }
            }

            return 0;
        }
        catch (Exception ex)
        {
            Emit(new { type = "fatal", message = ex.ToString() });
            return 1;
        }
        finally
        {
            Shutdown();
        }
    }

    private static bool IsWithinDirectory(string directory, string path)
    {
        var prefix = Path.TrimEndingDirectorySeparator(directory) + Path.DirectorySeparatorChar;
        return path.StartsWith(prefix, StringComparison.OrdinalIgnoreCase);
    }

    private static string UseOutputSnapshot(string hostApp)
    {
        var source = Path.GetDirectoryName(_appPath)!;
        var session = Path.GetFullPath(_sessionDir);
        var snapshot = Path.Combine(session, $"runtime-{Guid.NewGuid():N}");
        if (IsWithinDirectory(source, snapshot) || !IsWithinDirectory(source, _xamlAssembly))
            throw new IOException("Cannot isolate the startup output: the preview session must be outside the build output, and the AXAML assembly must be inside it.");

        Directory.CreateDirectory(snapshot);
        _snapshotDir = snapshot;
        CopyOutputDirectory(source, snapshot);

        _appPath = Path.Combine(snapshot, Path.GetRelativePath(source, _appPath));
        _xamlAssembly = Path.Combine(snapshot, Path.GetRelativePath(source, _xamlAssembly));
        if (!File.Exists(_appPath) || !File.Exists(_xamlAssembly))
            throw new IOException("The isolated preview is missing the startup or AXAML assembly. Build the startup project, then click Retry.");
        if (IsWithinDirectory(source, hostApp))
            hostApp = Path.Combine(snapshot, Path.GetRelativePath(source, hostApp));
        Log("Windows preview uses an isolated copy of the build output");
        return hostApp;
    }

    private static void CopyOutputDirectory(string source, string destination)
    {
        foreach (var entry in Directory.EnumerateFileSystemEntries(source))
        {
            var attributes = File.GetAttributes(entry);
            if (attributes.HasFlag(FileAttributes.ReparsePoint)) continue;
            var copy = Path.Combine(destination, Path.GetFileName(entry));
            if (attributes.HasFlag(FileAttributes.Directory))
            {
                Directory.CreateDirectory(copy);
                CopyOutputDirectory(entry, copy);
            }
            else
            {
                File.Copy(entry, copy);
            }
        }
    }

    /// <summary>
    /// Normalizes a path returned by MSBuild. On Unix MSBuild can still hand
    /// back backslashes from Avalonia's .props file
    /// (<c>.../buildTransitive/\..\tools\net8.0\designer\...</c>), which Unix
    /// runtimes do not treat as directory separators.
    /// </summary>
    private static string ResolveToolPath(string path, string baseDir)
    {
        path = path.Trim().Trim('"');
        if (Path.DirectorySeparatorChar == '/')
            path = path.Replace('\\', '/');
        if (!Path.IsPathRooted(path) && baseDir.Length > 0)
            path = Path.Combine(baseDir, path);
        return Path.GetFullPath(path);
    }

    /// <summary>
    /// The dotnet executable running this bridge. Passing its absolute path to
    /// HostApp works on macOS/Linux where a GUI-launched IDE's PATH may not
    /// contain the dotnet installation directory.
    /// </summary>
    private static string DotnetExecutable()
    {
        var processPath = Environment.ProcessPath;
        if (!string.IsNullOrEmpty(processPath))
        {
            var name = Path.GetFileNameWithoutExtension(processPath);
            if (string.Equals(name, "dotnet", StringComparison.OrdinalIgnoreCase))
                return processPath;
        }
        return "dotnet";
    }

    private static int FreePort()
    {
        var l = new TcpListener(IPAddress.Loopback, 0);
        l.Start();
        var port = ((IPEndPoint)l.LocalEndpoint).Port;
        l.Stop();
        return port;
    }

    private static Encoding HostConsoleEncoding()
    {
        if (!OperatingSystem.IsWindows())
            return new UTF8Encoding(false);
        try
        {
            Encoding.RegisterProvider(CodePagesEncodingProvider.Instance);
            var codePage = (int)GetOEMCP();
            if (codePage == 0)
                codePage = 936;
            return Encoding.GetEncoding(codePage);
        }
        catch
        {
            return Encoding.Latin1;
        }
    }

    [System.Runtime.InteropServices.DllImport("kernel32.dll")]
    private static extern uint GetOEMCP();

    private static void Listen(int port)
    {
        var transport = new BsonTcpTransport();
        transport.Listen(IPAddress.Loopback, port, OnConnected);
        _transport = transport;
    }

    private static void StartHost(string hostApp, int port, bool useShim)
    {
        var appDir = Path.GetDirectoryName(_appPath)!;
        var name = Path.GetFileNameWithoutExtension(_appPath);
        var runtimeConfig = Path.Combine(appDir, name + ".runtimeconfig.json");
        var depsFile = Path.Combine(appDir, name + ".deps.json");
        if (!File.Exists(runtimeConfig))
            throw new FileNotFoundException("The preview needs the project's .runtimeconfig.json. Build the startup project in OpenIDEA, check that it generates runtime configuration files, then click Retry.", runtimeConfig);
        var sessionId = Guid.NewGuid().ToString();

        var psi = new ProcessStartInfo(DotnetExecutable())
        {
            WorkingDirectory = Directory.Exists(_projectDir) ? _projectDir : appDir,
            RedirectStandardOutput = true,
            RedirectStandardError = true,
            RedirectStandardInput = false,
            UseShellExecute = false,
            CreateNoWindow = true,
        };
        // HostApp is a .NET console app: on Windows it writes with the console's
        // OEM code page (e.g. GBK / 936 on Chinese systems), while Unix uses UTF-8.
        // Decoding Windows output as UTF-8 garbles Chinese paths and exception text.
        var hostEncoding = HostConsoleEncoding();
        psi.StandardOutputEncoding = hostEncoding;
        psi.StandardErrorEncoding = hostEncoding;
        psi.ArgumentList.Add("exec");
        psi.ArgumentList.Add("--runtimeconfig");
        psi.ArgumentList.Add(runtimeConfig);
        if (File.Exists(depsFile))
        {
            psi.ArgumentList.Add("--depsfile");
            psi.ArgumentList.Add(depsFile);
        }
        psi.ArgumentList.Add(hostApp);
        psi.ArgumentList.Add("--transport");
        psi.ArgumentList.Add($"tcp-bson://127.0.0.1:{port}/");
        psi.ArgumentList.Add("--session-id");
        psi.ArgumentList.Add(sessionId);
        psi.ArgumentList.Add("--method");
        psi.ArgumentList.Add("avalonia-remote");
        string launchApp;
        if (useShim)
        {
            launchApp = Path.Combine(_sessionDir, "AvaloniaDesignHostShim.dll");
            psi.Environment["OPENIDEA_PREVIEW_REAL_APP"] = _appPath;
        }
        else
        {
            launchApp = _appPath;
            psi.Environment.Remove("OPENIDEA_PREVIEW_REAL_APP");
        }
        psi.ArgumentList.Add(launchApp);

        lock (HostErrorTail)
            HostErrorTail.Clear();
        var host = new Process { StartInfo = psi };
        host.OutputDataReceived += (_, e) =>
        {
            if (e.Data is { Length: > 0 }) Log("host: " + e.Data);
        };
        host.ErrorDataReceived += (_, e) =>
        {
            if (e.Data is not { Length: > 0 }) return;
            Log("host!: " + e.Data);
            lock (HostErrorTail)
            {
                HostErrorTail.AppendLine(e.Data);
                if (HostErrorTail.Length > 4000)
                    HostErrorTail.Remove(0, HostErrorTail.Length - 4000);
            }
        };
        _host = host;
        host.Start();
        host.BeginOutputReadLine();
        host.BeginErrorReadLine();
        _ = ReportHostExit(host, useShim);
        Log($"started {(useShim ? "design-only shim host" : "host app " + Path.GetFileName(hostApp))} on port {port}");
    }

    private static async Task ReportHostExit(Process host, bool shimAttempt)
    {
        await host.WaitForExitAsync();
        string detail;
        lock (HostErrorTail)
            detail = HostErrorTail.ToString().Trim();
        if (!shimAttempt && !_designerReady && !_shimRetryUsed && ShouldRetryWithDesignShim(detail))
        {
            _shimRetryUsed = true;
            if (TryStartDesignShim(detail))
                return;
        }
        Emit(new { type = "host-exited", code = host.ExitCode, detail });
    }

    /// <summary>
    /// The project's App.Initialize crashed before the designer session started
    /// (for example Prism.CreateShell resolving a window that needs runtime
    /// services). A design-only shim Application can still render XAML with the
    /// project's App.axaml styles, without running the real App.Initialize.
    /// </summary>
    private static bool ShouldRetryWithDesignShim(string detail) =>
        detail.Length > 0 &&
        !detail.Contains("You must install or update .NET", StringComparison.OrdinalIgnoreCase) &&
        (detail.Contains("Avalonia.AppBuilder.Setup", StringComparison.Ordinal) ||
         detail.Contains("Avalonia.DesignerSupport.Remote.RemoteDesignerEntryPoint.AppInitializer", StringComparison.Ordinal) ||
         detail.Contains("Unhandled exception.", StringComparison.Ordinal));

    private static bool TryStartDesignShim(string detail)
    {
        try
        {
            var shimPath = Path.Combine(_sessionDir, "AvaloniaDesignHostShim.dll");
            using var resource = typeof(Program).Assembly.GetManifestResourceStream("AvaloniaDesignHostShim.dll");
            if (resource is null)
            {
                Log("design-only host shim resource is missing");
                return false;
            }
            Directory.CreateDirectory(_sessionDir);
            using var buffer = new MemoryStream();
            resource.CopyTo(buffer);
            File.WriteAllBytes(shimPath, buffer.ToArray());

            Log("host application initialization failed; retrying with a design-only host (App.Initialize and Prism shell skipped)");
            if (detail.Length > 0)
                Log("host initialization error: " + detail.Split('\n')[0].Trim());
            try { _connection?.Dispose(); } catch { }
            _connection = null;
            _designerReady = false;
            _frameReady = false;
            _designHostShim = true;
            var port = FreePort();
            Listen(port);
            StartHost(_hostAppPath, port, useShim: true);
            return true;
        }
        catch (Exception ex)
        {
            Log("could not start the design-only host: " + ex.Message);
            return false;
        }
    }

    private static void OnConnected(IAvaloniaRemoteTransportConnection connection)
    {
        _connection = connection;
        connection.OnMessage += OnMessage;
        connection.OnException += (_, ex) => Log("transport exception: " + ex.Message);
        connection.Start();
        Log("host app connected");
    }

    private static void OnMessage(IAvaloniaRemoteTransportConnection connection, object message)
    {
        lock (UpdateLock)
            HandleMessage(message);
    }

    private static void HandleMessage(object message)
    {
        switch (message)
        {
            case StartDesignerSessionMessage:
                Send(new ClientSupportedPixelFormatsMessage { Formats = new[] { PixelFormat.Rgba8888 } });
                Send(new ClientRenderInfoMessage { DpiX = 96, DpiY = 96 });
                Send(new ClientViewportAllocatedMessage { Width = 900, Height = 640, DpiX = 96, DpiY = 96 });
                Emit(new { type = "ready" });
                _designerReady = true;
                SendUpdate();
                break;
            case UpdateXamlResultMessage result:
                if (!string.IsNullOrEmpty(result.Error))
                {
                    string? failingDesignContextType = null;
                    var withoutDesignDataContext = _currentXaml;
                    if (_skippedDesignContextType is null && MissingPublicConstructor.Match(result.Error) is { Success: true } constructor &&
                        TryRemoveDesignDataContext(_currentXaml, constructor.Groups["type"].Value, result.Exception?.LineNumber, out withoutDesignDataContext))
                        failingDesignContextType = constructor.Groups["type"].Value;

                    if (failingDesignContextType is not null)
                    {
                        _skippedDesignContextType = failingDesignContextType;
                        _currentXaml = withoutDesignDataContext;
                        Log("design-time DataContext could not be constructed; retrying without it");
                        SendUpdate();
                        break;
                    }
                    if (!_designSafe && IsConstructorUnderflow(result.Error) && TryCreateDesignSafeXaml(_currentXaml, out var designSafeXaml))
                    {
                        _designSafe = true;
                        _currentXaml = designSafeXaml;
                        SendUpdate();
                        break;
                    }
                    Emit(new
                    {
                        type = "error",
                        message = result.Error,
                        exception = result.Exception is null ? null : new
                        {
                            type = result.Exception.ExceptionType,
                            message = result.Exception.Message,
                            line = result.Exception.LineNumber,
                            position = result.Exception.LinePosition,
                        },
                    });
                }
                else
                {
                    _frameReady = true;
                    Emit(new { type = "ok", designContextType = _skippedDesignContextType, designSafe = _designSafe || _designHostShim });
                    ScheduleRepaint(_loadSerial);
                }
                break;
            case FrameMessage frame:
                try
                {
                    if (_frameReady) HandleFrame(frame);
                }
                catch (Exception ex)
                {
                    Log("frame error: " + ex);
                }
                Send(new FrameReceivedMessage { SequenceId = frame.SequenceId });
                break;
            case RequestViewportResizeMessage resize:
                if (Math.Abs(resize.Width - _viewportWidth) > 0.01 || Math.Abs(resize.Height - _viewportHeight) > 0.01)
                {
                    _viewportWidth = resize.Width;
                    _viewportHeight = resize.Height;
                    Log($"host requested viewport {resize.Width}x{resize.Height}");
                    Emit(new { type = "viewport", width = resize.Width, height = resize.Height });
                }
                break;
        }
    }

    // -----------------------------------------------------------------------
    // Input forwarding: the IDE's preview page sends pointer/keyboard events
    // and the host app feeds them to Avalonia's input pipeline, so controls
    // (buttons, text boxes, scrolling, keyboard navigation) behave like the
    // running application instead of a static picture.
    // -----------------------------------------------------------------------

    private static double Number(JsonElement el, string name, double fallback = 0)
    {
        return el.TryGetProperty(name, out var value) && value.ValueKind == JsonValueKind.Number
            ? value.GetDouble()
            : fallback;
    }

    private static InputModifiers[] ParseModifiers(JsonElement el)
    {
        if (!el.TryGetProperty("modifiers", out var mods) || mods.ValueKind != JsonValueKind.Array)
            return Array.Empty<InputModifiers>();
        var list = new List<InputModifiers>();
        foreach (var item in mods.EnumerateArray())
        {
            if (item.ValueKind == JsonValueKind.String &&
                Enum.TryParse<InputModifiers>(item.GetString(), ignoreCase: true, out var parsed))
                list.Add(parsed);
        }
        return list.ToArray();
    }

    private static ProtocolMouseButton ParseButton(JsonElement el)
    {
        var name = el.TryGetProperty("button", out var value) && value.ValueKind == JsonValueKind.String
            ? value.GetString()
            : null;
        return name?.ToLowerInvariant() switch
        {
            "left" => ProtocolMouseButton.Left,
            "right" => ProtocolMouseButton.Right,
            "middle" => ProtocolMouseButton.Middle,
            _ => ProtocolMouseButton.None,
        };
    }

    private static void HandleInput(JsonElement el)
    {
        var kind = el.TryGetProperty("kind", out var kindEl) ? kindEl.GetString() : null;
        var x = Number(el, "x");
        var y = Number(el, "y");
        var modifiers = ParseModifiers(el);
        switch (kind)
        {
            case "pointerMove":
                Send(new PointerMovedEventMessage { X = x, Y = y, Modifiers = modifiers });
                break;
            case "pointerDown":
                Send(new PointerPressedEventMessage { X = x, Y = y, Button = ParseButton(el), Modifiers = modifiers });
                break;
            case "pointerUp":
                Send(new PointerReleasedEventMessage { X = x, Y = y, Button = ParseButton(el), Modifiers = modifiers });
                break;
            case "wheel":
                Send(new ScrollEventMessage
                {
                    X = x,
                    Y = y,
                    DeltaX = Number(el, "dx"),
                    DeltaY = Number(el, "dy"),
                    Modifiers = modifiers,
                });
                break;
            case "keyDown":
            case "keyUp":
            {
                var keyName = el.TryGetProperty("key", out var keyEl) ? keyEl.GetString() : null;
                var physicalName = el.TryGetProperty("physicalKey", out var pkEl) ? pkEl.GetString() : null;
                Enum.TryParse<ProtocolKey>(keyName, ignoreCase: true, out var key);
                Enum.TryParse<PhysicalKey>(physicalName, ignoreCase: true, out var physical);
                var symbol = el.TryGetProperty("keySymbol", out var symEl) && symEl.ValueKind == JsonValueKind.String
                    ? symEl.GetString()
                    : null;
                Send(new KeyEventMessage
                {
                    IsDown = kind == "keyDown",
                    Key = key,
                    PhysicalKey = physical,
                    KeySymbol = symbol,
                    Modifiers = modifiers,
                });
                break;
            }
            case "text":
            {
                var text = el.TryGetProperty("text", out var textEl) ? textEl.GetString() : null;
                if (!string.IsNullOrEmpty(text))
                    Send(new TextInputEventMessage { Text = text, Modifiers = modifiers });
                break;
            }
        }
    }

    private static void Send(object message)
    {
        var c = _connection;
        if (c is null) return;
        lock (SendLock)
        {
            try { c.Send(message).GetAwaiter().GetResult(); }
            catch (Exception ex) { Log("send failed: " + ex.Message); }
        }
    }

    private static void SendUpdate()
    {
        if (!_designerReady || !_hasDocument) return;
        _frameReady = false;
        _loadSerial++;
        Send(new UpdateXamlMessage
        {
            Xaml = _currentXaml,
            AssemblyPath = _xamlAssembly,
            XamlFileProjectPath = _xamlProjectPath,
        });
    }

    // The first picture after a page load can be captured before the visual tree
    // has painted its content (blank/transparent). Asking for one more frame
    // shortly after the load result produces the real page without reloading the
    // XAML, so switching pages never leaves the preview blank.
    private static void ScheduleRepaint(int serial)
    {
        var viewportWidth = _viewportWidth > 0 ? _viewportWidth : 900;
        var viewportHeight = _viewportHeight > 0 ? _viewportHeight : 640;
        Task.Run(async () =>
        {
            await Task.Delay(140);
            if (serial != _loadSerial || _connection is null)
                return;
            Send(new ClientViewportAllocatedMessage
            {
                Width = viewportWidth,
                Height = viewportHeight,
                DpiX = 96,
                DpiY = 96,
            });
        });
    }

    private static void SendViewport(double width, double height)
    {
        Send(new ClientViewportAllocatedMessage { Width = width, Height = height, DpiX = 96, DpiY = 96 });
    }

    private static void HandleFrame(FrameMessage frame)
    {
        if (frame.Width <= 0 || frame.Height <= 0 || frame.Data is null || frame.Data.Length == 0)
            return;

        var png = PngWriter.Encode(frame);
        var tmp = _framePath + ".tmp";
        File.WriteAllBytes(tmp, png);
        File.Move(tmp, _framePath, true);
        _frameSeq++;
        Emit(new { type = "frame", seq = _frameSeq, width = frame.Width, height = frame.Height, bytes = png.Length });
    }

    private static void Shutdown()
    {
        try { _connection?.Dispose(); } catch { }
        _transport = null;
        try
        {
            if (_host is { HasExited: false })
            {
                _host.Kill(true);
                _host.WaitForExit(2000);
            }
        }
        catch { }
        if (_snapshotDir is not { } snapshot) return;
        try
        {
            var session = Path.GetFullPath(_sessionDir);
            if (IsWithinDirectory(session, snapshot) && Path.GetFileName(snapshot).StartsWith("runtime-", StringComparison.Ordinal) &&
                (File.GetAttributes(snapshot) & FileAttributes.ReparsePoint) == 0)
                Directory.Delete(snapshot, recursive: true);
        }
        catch (Exception ex) when (ex is IOException or UnauthorizedAccessException)
        {
            Log("could not remove the preview runtime copy: " + ex.Message);
        }
    }
}

internal static class PngWriter
{
    private static readonly uint[] CrcTable = BuildCrcTable();

    private static uint[] BuildCrcTable()
    {
        var table = new uint[256];
        for (uint n = 0; n < 256; n++)
        {
            var c = n;
            for (var k = 0; k < 8; k++)
                c = (c & 1) != 0 ? 0xEDB88320u ^ (c >> 1) : c >> 1;
            table[n] = c;
        }
        return table;
    }

    private static uint Crc32(byte[] data, int offset, int count)
    {
        var c = 0xFFFFFFFFu;
        for (var i = 0; i < count; i++)
            c = CrcTable[(c ^ data[offset + i]) & 0xFF] ^ (c >> 8);
        return c ^ 0xFFFFFFFFu;
    }

    private static void WriteChunk(Stream s, string type, byte[] data)
    {
        Span<byte> len = stackalloc byte[4];
        System.Buffers.Binary.BinaryPrimitives.WriteUInt32BigEndian(len, (uint)data.Length);
        s.Write(len);
        var typeBytes = Encoding.ASCII.GetBytes(type);
        s.Write(typeBytes);
        s.Write(data);
        var crcInput = new byte[4 + data.Length];
        Buffer.BlockCopy(typeBytes, 0, crcInput, 0, 4);
        Buffer.BlockCopy(data, 0, crcInput, 4, data.Length);
        Span<byte> crc = stackalloc byte[4];
        System.Buffers.Binary.BinaryPrimitives.WriteUInt32BigEndian(crc, Crc32(crcInput, 0, crcInput.Length));
        s.Write(crc);
    }

    /// <summary>Encodes an Avalonia FrameMessage (4 bytes per pixel) as a PNG.</summary>
    public static byte[] Encode(FrameMessage frame)
    {
        var w = frame.Width;
        var h = frame.Height;
        var stride = frame.Stride > 0 ? frame.Stride : w * 4;
        var src = frame.Data;

        // Scanlines with filter byte 0. Always emit RGBA (color type 6).
        var raw = new byte[h * (1 + w * 4)];
        var di = 0;
        for (var y = 0; y < h; y++)
        {
            raw[di++] = 0;
            var row = y * stride;
            for (var x = 0; x < w; x++)
            {
                var si = row + x * 4;
                if (si + 3 >= src.Length)
                {
                    di += 4;
                    continue;
                }
                if (frame.Format == PixelFormat.Bgra8888)
                {
                    raw[di++] = src[si + 2];
                    raw[di++] = src[si + 1];
                    raw[di++] = src[si];
                    raw[di++] = src[si + 3];
                }
                else
                {
                    raw[di++] = src[si];
                    raw[di++] = src[si + 1];
                    raw[di++] = src[si + 2];
                    raw[di++] = src[si + 3];
                }
            }
        }

        using var idat = new MemoryStream();
        using (var z = new ZLibStream(idat, CompressionLevel.Fastest, leaveOpen: true))
            z.Write(raw, 0, raw.Length);

        using var png = new MemoryStream();
        png.Write(new byte[] { 0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A });

        var ihdr = new byte[13];
        System.Buffers.Binary.BinaryPrimitives.WriteUInt32BigEndian(ihdr.AsSpan(0), (uint)w);
        System.Buffers.Binary.BinaryPrimitives.WriteUInt32BigEndian(ihdr.AsSpan(4), (uint)h);
        ihdr[8] = 8;  // bit depth
        ihdr[9] = 6;  // RGBA
        ihdr[10] = 0; // deflate
        ihdr[11] = 0; // adaptive filtering
        ihdr[12] = 0; // no interlace
        WriteChunk(png, "IHDR", ihdr);
        WriteChunk(png, "IDAT", idat.ToArray());
        WriteChunk(png, "IEND", Array.Empty<byte>());
        return png.ToArray();
    }
}
