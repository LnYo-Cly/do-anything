using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.IO;
using System.Security.Cryptography;
using System.Text;
using System.Threading.Tasks;
using System.Web.Script.Serialization;

using Map = System.Collections.Generic.Dictionary<string, object>;

internal static class Wire {
    internal const int DriverLimit = 16 * 1024 * 1024;

    private static JavaScriptSerializer Serializer() {
        return new JavaScriptSerializer { MaxJsonLength = DriverLimit, RecursionLimit = 32 };
    }

    internal static string Json(object value) { return Serializer().Serialize(value); }
    internal static Map Parse(string line) { return Serializer().DeserializeObject(line) as Map; }

    internal static Map Obj(params object[] pairs) {
        var result = new Map(StringComparer.Ordinal);
        for (int i = 0; i < pairs.Length; i += 2) result.Add((string)pairs[i], pairs[i + 1]);
        return result;
    }

    internal static object Field(Map map, string key) {
        object value;
        return map != null && map.TryGetValue(key, out value) ? value : null;
    }

    internal static long? Int(object value) {
        if (value is int) return (int)value;
        if (value is long) return (long)value;
        if (value is uint) return (uint)value;
        return null;
    }

    internal static bool IsError(Map reply) {
        var flag = Field(reply, "isError");
        return reply == null || reply.ContainsKey("isError") && (!(flag is bool) || (bool)flag);
    }

    internal static string Line(TextReader reader, int limit) {
        var line = new StringBuilder();
        for (int c = reader.Read(); c != -1; c = reader.Read()) {
            if (c == '\n') return line.ToString();
            if (line.Length == limit) throw new IOException("JSON line exceeds the limit");
            line.Append((char)c);
        }
        if (line.Length == 0) return null;
        throw new IOException("Unterminated JSON line");
    }
}

internal sealed class McpDriver {
    private const string DriverHash = "71c6a8f85f42b5c46c657e2eb277516d44e540b0eeddf197ac4ed6a60dc9b70f";
    private const string UiaHash = "ef011755a930af02eb422b211a60aef814e11bc6e0b4bd34e9fcf6aa083fcdee";
    private readonly StreamReader input;
    private readonly StreamWriter output;
    private int id;

    private McpDriver(Process process) {
        input = process.StandardOutput;
        output = process.StandardInput;
        output.NewLine = "\n";
        output.AutoFlush = true;
    }

    internal static Map Run(WindowBinding target, PointInFrame point) {
        var exe = WindowsTarget.LocalExe(Environment.GetEnvironmentVariable("DA_CUA_DRIVER"), "DA_CUA_DRIVER");
        var helper = Path.Combine(Path.GetDirectoryName(exe), "cua-driver-uia.exe");
        using (CheckFile(exe, DriverHash))
        using (CheckFile(helper, UiaHash)) {
            var dir = Path.Combine(Path.GetTempPath(), "da-cua-" + Guid.NewGuid().ToString("N"));
            try {
                Directory.CreateDirectory(dir);
                ProcessContainment.Ensure();
                var start = Prepare(exe, dir, target);
                using (var process = Process.Start(start)) {
                    if (process == null) throw new AdapterError("Cannot start pinned Cua Driver; no click sent.");
                    var exchange = new McpDriver(process);
                    var task = Task.Factory.StartNew(() => exchange.Dispatch(target, point));
                    try {
                        // Bound both pipe directions and the whole exchange, not each response.
                        if (!task.Wait(15000))
                            throw new AdapterError("Cua interaction timed out; application effect is unknown; no retry was made. Check application state before repeating.");
                        return task.Result;
                    } catch (AggregateException e) {
                        var known = e.InnerException as AdapterError;
                        if (known != null) throw known;
                        throw new AdapterError("Cua protocol failed; application effect is unknown; no retry was made. Check application state before repeating.");
                    } finally {
                        // Closing stdin is the pinned runtime's normal shutdown path. Never
                        // close a pipe used by a still-blocked task until the child is stopped.
                        if (task.IsCompleted) {
                            try { process.StandardInput.Close(); } catch (IOException) { }
                            process.WaitForExit(1500);
                        }
                        if (!process.HasExited) {
                            try { process.Kill(); } catch (InvalidOperationException) { }
                            process.WaitForExit(1000);
                        }
                    }
                }
            } finally {
                try { Directory.Delete(dir, true); }
                catch (IOException) { }
                catch (UnauthorizedAccessException) { }
            }
        }
    }

    private static FileStream CheckFile(string path, string expected) {
        FileStream stream = null;
        try {
            // Keep the verified executable open for the lifetime of the child, so
            // an update in place cannot replace a checked binary before launch.
            stream = File.Open(path, FileMode.Open, FileAccess.Read, FileShare.Read);
            using (var sha = SHA256.Create()) {
                var got = BitConverter.ToString(sha.ComputeHash(stream)).Replace("-", "");
                if (String.Equals(got, expected, StringComparison.OrdinalIgnoreCase)) return stream;
            }
        } catch (IOException) { }
        catch (UnauthorizedAccessException) { }
        if (stream != null) stream.Dispose();
        throw new AdapterError("Cua binaries do not match the pinned Windows x64 0.69.0 release; check DA_CUA_DRIVER and its UIA helper.");
    }

    private static ProcessStartInfo Prepare(string exe, string dir, WindowBinding target) {
        var manifest = Path.Combine(dir, "capabilities.yaml");
        var policy = Path.Combine(dir, "policy.yaml");
        // JSON is a YAML subset, but the driver selects its parser by extension.
        File.WriteAllText(manifest, Wire.Json(Wire.Obj("version", 3, "expires_after", "2m", "idle_timeout", "1m",
            "allow", Wire.Obj("tools", new[] { "get_window_state", "click" }),
            "resources", Wire.Obj("desktop", Wire.Obj("display", false), "apps",
                new[] { Wire.Obj("executable", target.Executable, "windows", "all", "launch", false) }))));
        var read = ExactTarget(target);
        read["include_screenshot"] = Allowed(true);
        read["include_accessibility_tree"] = Allowed(false);
        read["max_image_dimension"] = Allowed(0);
        read["screenshot_out_file"] = Absent();
        var click = ExactTarget(target);
        click["scope"] = Allowed("window");
        click["delivery_mode"] = Allowed("background");
        click["button"] = Allowed("left");
        click["count"] = Allowed(1);
        foreach (string field in new[] { "target", "element_token", "action", "modifier", "from_zoom" })
            click[field] = Absent();
        File.WriteAllText(policy, Wire.Json(Wire.Obj("allow", Wire.Obj("rules", new[] {
            Wire.Obj("tool", "get_window_state", "constraints", read), Wire.Obj("tool", "click", "constraints", click)
        }))));

        var start = new ProcessStartInfo(exe, "mcp --direct") {
            WorkingDirectory = dir, UseShellExecute = false, CreateNoWindow = true,
            RedirectStandardInput = true, RedirectStandardOutput = true,
            StandardOutputEncoding = new UTF8Encoding(false, true)
        };
        start.EnvironmentVariables.Clear();
        foreach (string name in new[] { "SYSTEMROOT", "WINDIR", "SYSTEMDRIVE", "COMSPEC", "PROCESSOR_ARCHITECTURE",
                                         "PROGRAMFILES", "PROGRAMFILES(X86)", "PROGRAMW6432", "SESSIONNAME",
                                         "CUA_DRIVER_MANAGED_POLICY_FILE" }) {
            var value = Environment.GetEnvironmentVariable(name);
            if (!String.IsNullOrEmpty(value)) start.EnvironmentVariables[name] = value;
        }
        foreach (string name in new[] { "HOME", "USERPROFILE", "LOCALAPPDATA", "APPDATA", "TEMP", "TMP",
            "CUA_DRIVER_RS_HOME", "CUA_DRIVER_TELEMETRY_HOME" }) start.EnvironmentVariables[name] = dir;
        var env = start.EnvironmentVariables;
        env["CUA_DRIVER_PERMISSION_MODE"] = "bounded";
        env["CUA_DRIVER_CAPABILITY_MANIFEST_FILE"] = manifest;
        env["CUA_DRIVER_CAPABILITY_MANIFEST_APPROVED"] = "1";
        env["CUA_DRIVER_POLICY_FILE"] = policy;
        env["DO_NOT_TRACK"] = "1";
        env["CUA_TELEMETRY"] = "0";
        env["CUA_DRIVER_RS_TELEMETRY_ENABLED"] = "false";
        env["CUA_DRIVER_RS_UPDATE_CHECK"] = "false";
        return start;
    }

    private static Map ExactTarget(WindowBinding target) {
        return Wire.Obj("pid", Allowed(target.Pid), "window_id", Allowed(target.Hwnd));
    }

    private static Map Allowed(object value) { return Wire.Obj("allowed", new[] { value }); }
    private static Map Absent() { return Wire.Obj("optional", true, "allowed", new object[0]); }

    private Map Dispatch(WindowBinding target, PointInFrame point) {
        var init = Request("initialize", Wire.Obj("protocolVersion", "2024-11-05", "capabilities", Wire.Obj(),
            "clientInfo", Wire.Obj("name", "da-windows-cua", "version", "0.1.0")));
        if (Wire.Field(init, "serverInfo") as Map == null)
            throw new AdapterError("Pinned Cua MCP initialization failed; no click sent.");
        Send(Wire.Obj("jsonrpc", "2.0", "method", "notifications/initialized"));
        var listed = Request("tools/list", Wire.Obj());
        var tools = Wire.Field(listed, "tools") as object[];
        var allowed = new HashSet<string>(StringComparer.Ordinal);
        if (tools != null) foreach (var t in tools) allowed.Add(Wire.Field(t as Map, "name") as string);
        if (tools == null || tools.Length != 2 || !allowed.SetEquals(new[] { "get_window_state", "click" }) ||
            Wire.Field(listed, "nextCursor") != null)
            throw new AdapterError("Cua did not expose the expected bounded tool set; no click sent.");
        var before = WindowsTarget.Check(target);
        return BackgroundClick.Dispatch(target, point, () => {
            var after = WindowsTarget.Check(target);
            if (!before.Bounds.Equals(after.Bounds))
                throw new AdapterError("Cua target moved or resized between capture and click; no click sent.");
        }, (tool, args) => Request("tools/call", Wire.Obj("name", tool, "arguments", args)));
    }

    private Map Request(string method, Map parameters) {
        int requestId = ++id;
        Send(Wire.Obj("jsonrpc", "2.0", "method", method, "params", parameters, "id", requestId));
        for (int i = 0; i < 32; ++i) {
            var line = Wire.Line(input, Wire.DriverLimit);
            if (line == null) break;
            var reply = Wire.Parse(line);
            if ((Wire.Field(reply, "jsonrpc") as string) != "2.0") break;
            if (Wire.Int(Wire.Field(reply, "id")) != requestId) continue;
            var value = Wire.Field(reply, "result") as Map;
            if (value != null && !reply.ContainsKey("error")) return value;
            break;
        }
        throw new AdapterError("Cua did not return a valid protocol result.");
    }

    private void Send(Map request) { output.WriteLine(Wire.Json(request)); }
}
