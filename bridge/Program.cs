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
using System.IO.Compression;
using System.Net;
using System.Net.Sockets;
using System.Text;
using System.Text.Json;
using System.Text.RegularExpressions;
using Avalonia.Remote.Protocol;
using Avalonia.Remote.Protocol.Designer;
using Avalonia.Remote.Protocol.Viewport;

namespace AvaloniaPreviewBridge;

internal static class Program
{
    private static readonly object OutLock = new();
    private static readonly object SendLock = new();

    private static string _appPath = "";
    private static string _projectDir = "";
    private static string _sessionDir = "";
    private static string _xamlProjectPath = "";
    private static string _framePath = "";
    private static IAvaloniaRemoteTransportConnection? _connection;
    private static Process? _host;
    private static string _currentXaml = "";
    private static int _frameSeq;
    private static volatile bool _updating;
    private static readonly StringBuilder HostLog = new();
    private static string _relXamlPath = "";
    private static string _xamlPath = "";
    private static string _originalXaml = "";
    private static bool _designSafe;
    private static int _suppressedUnderflows;

    // Avalonia's runtime XAML compiler instantiates the x:Class type through its
    // parameterless constructor. Views that use DI constructors make XamlX emit
    // `newobj` without arguments, which surfaces as:
    //   "Error during IL verification: Stack underflow at 0000: newobj".
    // A design preview does not need the code-behind type, so on that specific
    // failure we retry with a copy that omits x:Class and event handlers.
    private static readonly Regex XClassAttribute = new(
        @"\s+x:Class\s*=\s*(?:""[^""]*""|'[^']*')",
        RegexOptions.Compiled);

    private static readonly Regex EventHandlerAttribute = new(
        @"\s+(?:Loaded|Unloaded|Initialized|AttachedToVisualTree|DetachedFromVisualTree|" +
        @"Click|DoubleClick|Tapped|DoubleTapped|RightTapped|Holding|" +
        @"PointerPressed|PointerReleased|PointerMoved|PointerEntered|PointerExited|" +
        @"PointerWheelChanged|PointerCaptureLost|KeyDown|KeyUp|TextInput|" +
        @"GotFocus|LostFocus|SelectionChanged|TextChanged|ValueChanged|" +
        @"Checked|Unchecked|IsCheckedChanged|Closing|Closed|Opened|" +
        @"Activated|Deactivated|Resized|WindowStateChanged|PropertyChanged|" +
        @"DataContextChanged|SizeChanged|LayoutUpdated|ScrollChanged|" +
        @"Drop|DragEnter|DragLeave|DragOver|DragDrop|" +
        @"GotMouseCapture|LostMouseCapture|MouseEnter|MouseLeave|MouseMove|MouseDown|MouseUp)" +
        @"\s*=\s*(?:""[^""]*""|'[^']*')",
        RegexOptions.Compiled);

    /// <summary>
    /// Returns a XAML document that can be rendered without the code-behind type.
    /// The editor sometimes includes a UTF-8 BOM in the document text; XamlX's
    /// XML parser rejects a leading U+FEFF in a .NET string.
    /// </summary>
    private static string ToDesignSafeXaml(string xaml)
    {
        var classes = XClassAttribute.Matches(xaml).Count;
        var events = EventHandlerAttribute.Matches(xaml).Count;
        var result = XClassAttribute.Replace(xaml.TrimStart('\uFEFF'), "");
        result = EventHandlerAttribute.Replace(result, "");
        Log($"design-safe preview: removed x:Class ({classes}) and event handler ({events}) attributes");
        return result;
    }

    private static bool IsConstructorUnderflow(string? error) =>
        error is not null &&
        error.Contains("IL verification", StringComparison.OrdinalIgnoreCase) &&
        error.Contains("newobj", StringComparison.OrdinalIgnoreCase) &&
        error.Contains("Stack underflow", StringComparison.OrdinalIgnoreCase);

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
        // into "ï»¿" and corrupts non-ASCII XAML text.
        Console.InputEncoding = new UTF8Encoding(false);
        Console.OutputEncoding = new UTF8Encoding(false);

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
            _originalXaml = File.ReadAllText(_xamlPath).TrimStart('\uFEFF');
            _currentXaml = _originalXaml;
            _appPath = Path.GetFullPath(_appPath);
            hostApp = Path.GetFullPath(hostApp);

            var port = FreePort();
            var transport = new BsonTcpTransport();
            transport.Listen(IPAddress.Loopback, port, OnConnected);

            StartHost(hostApp, port);

            // stdin protocol from the plugin: one JSON object per line.
            string? line;
            while ((line = Console.In.ReadLine()) is not null)
            {
                try
                {
                    using var doc = JsonDocument.Parse(line);
                    var op = doc.RootElement.TryGetProperty("op", out var opEl) ? opEl.GetString() : null;
                    switch (op)
                    {
                        case "update":
                            if (doc.RootElement.TryGetProperty("xaml", out var xamlEl) && xamlEl.GetString() is { } xaml)
                            {
                                _originalXaml = xaml.TrimStart('\uFEFF');
                                _currentXaml = _originalXaml;
                                _designSafe = false;
                                _suppressedUnderflows = 0;
                                if (doc.RootElement.TryGetProperty("xamlRel", out var relEl) && relEl.GetString() is { Length: > 0 } rel)
                                {
                                    _xamlProjectPath = rel.StartsWith('/') ? rel : "/" + rel;
                                    _relXamlPath = _xamlProjectPath.TrimStart('/');
                                }
                                SendUpdate();
                            }
                            break;
                        case "resize":
                            if (doc.RootElement.TryGetProperty("width", out var wEl) && doc.RootElement.TryGetProperty("height", out var hEl))
                                SendViewport(wEl.GetDouble(), hEl.GetDouble());
                            break;
                        case "quit":
                            Shutdown();
                            return 0;
                    }
                }
                catch (Exception ex)
                {
                    Log("bad stdin message: " + ex.Message);
                }
            }

            Shutdown();
            return 0;
        }
        catch (Exception ex)
        {
            Emit(new { type = "fatal", message = ex.ToString() });
            Shutdown();
            return 1;
        }
    }

    private static int FreePort()
    {
        var l = new TcpListener(IPAddress.Loopback, 0);
        l.Start();
        var port = ((IPEndPoint)l.LocalEndpoint).Port;
        l.Stop();
        return port;
    }

    private static void StartHost(string hostApp, int port)
    {
        var appDir = Path.GetDirectoryName(_appPath)!;
        var name = Path.GetFileNameWithoutExtension(_appPath);
        var runtimeConfig = Path.Combine(appDir, name + ".runtimeconfig.json");
        var depsFile = Path.Combine(appDir, name + ".deps.json");
        var sessionId = Guid.NewGuid().ToString();

        var psi = new ProcessStartInfo("dotnet")
        {
            WorkingDirectory = Directory.Exists(_projectDir) ? _projectDir : appDir,
            RedirectStandardOutput = true,
            RedirectStandardError = true,
            RedirectStandardInput = false,
            UseShellExecute = false,
            CreateNoWindow = true,
        };
        psi.ArgumentList.Add("exec");
        if (File.Exists(runtimeConfig))
        {
            psi.ArgumentList.Add("--runtimeconfig");
            psi.ArgumentList.Add(runtimeConfig);
        }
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
        psi.ArgumentList.Add(_appPath);

        var host = new Process { StartInfo = psi, EnableRaisingEvents = true };
        host.OutputDataReceived += (_, e) =>
        {
            if (e.Data is { Length: > 0 }) Log("host: " + e.Data);
        };
        host.ErrorDataReceived += (_, e) =>
        {
            if (e.Data is { Length: > 0 }) Log("host!: " + e.Data);
        };
        host.Exited += (_, _) =>
        {
            Emit(new { type = "host-exited", code = SafeExitCode(host) });
        };
        _host = host;
        host.Start();
        host.BeginOutputReadLine();
        host.BeginErrorReadLine();
        Log($"started host app {Path.GetFileName(hostApp)} on port {port}");
    }

    private static int SafeExitCode(Process p)
    {
        try { return p.ExitCode; } catch { return -1; }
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
        switch (message)
        {
            case StartDesignerSessionMessage:
                Send(new ClientSupportedPixelFormatsMessage { Formats = new[] { PixelFormat.Rgba8888 } });
                Send(new ClientRenderInfoMessage { DpiX = 96, DpiY = 96 });
                Send(new ClientViewportAllocatedMessage { Width = 900, Height = 640, DpiX = 96, DpiY = 96 });
                Emit(new { type = "ready" });
                SendUpdate();
                break;
            case UpdateXamlResultMessage result:
                if (!string.IsNullOrEmpty(result.Error))
                {
                    if (!_designSafe && IsConstructorUnderflow(result.Error))
                    {
                        _designSafe = true;
                        // HostApp can report the same failed update twice; ignore the
                        // first stale error that arrives after the retry is sent.
                        _suppressedUnderflows = 1;
                        _currentXaml = ToDesignSafeXaml(_originalXaml);
                        SendUpdate();
                        break;
                    }
                    if (_designSafe && _suppressedUnderflows > 0 && IsConstructorUnderflow(result.Error))
                    {
                        _suppressedUnderflows--;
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
                    Emit(new { type = "ok" });
                }
                break;
            case FrameMessage frame:
                try
                {
                    HandleFrame(frame);
                }
                catch (Exception ex)
                {
                    Log("frame error: " + ex);
                }
                Send(new FrameReceivedMessage { SequenceId = frame.SequenceId });
                break;
            case RequestViewportResizeMessage resize:
                Log($"host requested viewport {resize.Width}x{resize.Height}");
                break;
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
        Send(new UpdateXamlMessage
        {
            Xaml = _currentXaml,
            AssemblyPath = _appPath,
            XamlFileProjectPath = _xamlProjectPath,
        });
    }

    private static void SendViewport(double width, double height)
    {
        Send(new ClientViewportAllocatedMessage { Width = width, Height = height, DpiX = 96, DpiY = 96 });
        SendUpdate();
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
        try
        {
            if (_host is { HasExited: false })
            {
                _host.Kill(true);
                _host.WaitForExit(2000);
            }
        }
        catch { }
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
