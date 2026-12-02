using System;
using System.Collections.Generic;
using System.IO;
using System.Text;

using Map = System.Collections.Generic.Dictionary<string, object>;

internal sealed class AdapterError : Exception {
    internal readonly int Code;
    internal AdapterError(string message, int code = -32000) : base(message) { Code = code; }
}

internal sealed class PointInFrame {
    internal readonly int X, Y, Width, Height;
    internal PointInFrame(int x, int y, int width, int height) {
        X = x; Y = y; Width = width; Height = height;
    }
}

internal static class BackgroundClick {
    internal static Map Dispatch(WindowBinding window, PointInFrame point, Action verify,
                                 Func<string, Map, Map> call) {
        var shot = call("get_window_state", Wire.Obj("pid", window.Pid, "window_id", window.Hwnd,
            "include_screenshot", true, "include_accessibility_tree", false, "max_image_dimension", 0));
        var data = Wire.Field(shot, "structuredContent") as Map;
        if (Wire.IsError(shot) || data == null || Wire.Field(data, "screenshot_error") != null)
            throw new AdapterError("Cua could not capture the target window; no click sent.");
        if (Wire.Int(Wire.Field(data, "pid")) != window.Pid ||
            Wire.Int(Wire.Field(data, "window_id")) != window.Hwnd)
            throw new AdapterError("Cua capture did not identify the attached target; no click sent.");
        if (Wire.Int(Wire.Field(data, "screenshot_width")) != point.Width ||
            Wire.Int(Wire.Field(data, "screenshot_height")) != point.Height || !MatchesPng(shot, point))
            throw new AdapterError("Cua capture frame does not match the case's frame; no click sent.");
        var capture = Wire.Field(data, "capture_id") as string;
        if (String.IsNullOrWhiteSpace(capture) || capture.Length > 128)
            throw new AdapterError("Cua did not register the capture in this connection; no click sent.");

        verify();
        Map outcome;
        try {
            outcome = call("click", Wire.Obj("pid", window.Pid, "window_id", window.Hwnd,
                "scope", "window", "delivery_mode", "background", "button", "left", "count", 1,
                "capture_id", capture, "x", point.X, "y", point.Y));
        } catch (AdapterError) {
            throw new AdapterError("Cua click reply unavailable; the application effect is unknown; no retry was made. Check application state before repeating.");
        }
        var result = Wire.Field(outcome, "structuredContent") as Map;
        var effect = Wire.Field(result, "effect") as string;
        var delivery = Wire.Field(Wire.Field(result, "delivery") as Map, "mode") as string;
        var route = Wire.Field(result, "route") as string;
        if (Wire.IsError(outcome) || (effect != "unverifiable" && effect != "confirmed") ||
            delivery != "background" || (route != "synthetic_events" && route != "accessibility"))
            throw new AdapterError("Cua did not acknowledge a supported background click; no retry was made. Check application state before repeating.");
        return Wire.Obj("dispatch", "acknowledged", "delivery", "background", "application_verified", false);
    }

    // The pinned driver validates capture ownership and consumes capture_id at
    // input admission. Check only the PNG header here: the caller never needs
    // decoded screen contents or their own DPI/DWM coordinate transformation.
    private static bool MatchesPng(Map reply, PointInFrame point) {
        var content = Wire.Field(reply, "content") as object[];
        string image = null;
        if (content == null) return false;
        foreach (object part in content) {
            var fields = part as Map;
            if ((Wire.Field(fields, "type") as string) != "image") continue;
            if (image != null || (Wire.Field(fields, "mimeType") as string) != "image/png") return false;
            image = Wire.Field(fields, "data") as string;
            if (image == null || image.Length < 32) return false;
        }
        if (image == null) return false;
        byte[] header;
        try { header = Convert.FromBase64String(image.Substring(0, 32)); }
        catch (FormatException) { return false; }
        byte[] prefix = { 137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82 };
        if (header.Length != 24) return false;
        for (int i = 0; i < prefix.Length; ++i) if (header[i] != prefix[i]) return false;
        return BigEndian(header, 16) == point.Width && BigEndian(header, 20) == point.Height;
    }

    private static uint BigEndian(byte[] b, int i) {
        return ((uint)b[i] << 24) | ((uint)b[i + 1] << 16) | ((uint)b[i + 2] << 8) | b[i + 3];
    }
}

internal sealed class Adapter {
    private const string Kind = "cua";
    private readonly Dictionary<string, WindowBinding> sessions = new Dictionary<string, WindowBinding>();

    internal static Map Manifest() {
        var pid = Integer(1, UInt32.MaxValue);
        var hwnd = Integer(1, Int64.MaxValue);
        var position = Integer(0, 8191);
        var dimension = Integer(1, 8192);
        return Wire.Obj("name", "Windows Cua background click", "version", "0.1.0",
            "steps", new[] {
                Step("cua.attach", "Bind one authorized Windows Forms window", Shape(Wire.Obj("pid", pid, "hwnd", hwnd), "pid", "hwnd")),
                Step("cua.click", "Request one background-only left click in target capture pixels", Shape(Wire.Obj(
                    "at", Shape(Wire.Obj("x", position, "y", position), "x", "y"),
                    "frame", Shape(Wire.Obj("width", dimension, "height", dimension), "width", "height")), "at", "frame"))
            }, "sessions", new[] { Wire.Obj("kind", Kind, "detachable", false) });
    }

    private static Map Step(string name, string summary, Map schema) {
        return Wire.Obj("name", name, "summary", summary, "args_schema", schema,
            "allow_retry", false, "session_kind", Kind);
    }

    private static Map Shape(Map props, params string[] required) {
        return Wire.Obj("type", "object", "properties", props, "required", required, "additionalProperties", false);
    }

    private static Map Integer(long min, long max) {
        return Wire.Obj("type", "integer", "minimum", min, "maximum", max);
    }

    internal static void Validate(string step, Map args) {
        if (step == "cua.attach") {
            RequireKeys(args, "pid", "hwnd");
            Number(args, "pid", 1, UInt32.MaxValue);
            Number(args, "hwnd", 1, Int64.MaxValue);
        } else if (step == "cua.click") {
            ParsePoint(args);
        } else {
            throw new AdapterError("Unknown Cua step; use cua.attach or cua.click.", -32602);
        }
    }

    private static PointInFrame ParsePoint(Map args) {
        RequireKeys(args, "at", "frame");
        var at = Wire.Field(args, "at") as Map;
        var frame = Wire.Field(args, "frame") as Map;
        RequireKeys(at, "x", "y");
        RequireKeys(frame, "width", "height");
        int x = (int)Number(at, "x", 0, 8191), y = (int)Number(at, "y", 0, 8191);
        int width = (int)Number(frame, "width", 1, 8192), height = (int)Number(frame, "height", 1, 8192);
        if (x >= width || y >= height) throw new AdapterError("Cua click point is outside the requested capture frame.", -32602);
        return new PointInFrame(x, y, width, height);
    }

    private static void RequireKeys(Map args, params string[] names) {
        if (args == null || args.Count != names.Length)
            throw new AdapterError("Invalid Cua arguments: provide exactly the fields declared by da schema.", -32602);
        foreach (string name in names) {
            if (!args.ContainsKey(name)) throw new AdapterError("Invalid Cua arguments: missing " + name + ".", -32602);
        }
    }

    private static long Number(Map args, string name, long min, long max) {
        var value = Wire.Int(Wire.Field(args, name));
        if (!value.HasValue || value < min || value > max)
            throw new AdapterError("Invalid Cua arguments: " + name + " must be an integer in range.", -32602);
        return value.Value;
    }

    internal Map Run(string step, Map args, string handle) {
        if (step == "cua.attach") {
            Validate(step, args);
            if (handle != null) throw new AdapterError("This case already has a Cua target; attach once per case.");
            var allowed = WindowsTarget.LocalExe(Environment.GetEnvironmentVariable("DA_CUA_TARGET_EXE"), "DA_CUA_TARGET_EXE");
            var window = WindowsTarget.Probe((uint)Number(args, "pid", 1, UInt32.MaxValue),
                                           Number(args, "hwnd", 1, Int64.MaxValue));
            if (!String.Equals(allowed, window.Executable, StringComparison.OrdinalIgnoreCase))
                throw new AdapterError("Cua target is not the executable authorized by DA_CUA_TARGET_EXE.");
            var token = Guid.NewGuid().ToString("N");
            sessions.Add(token, window);
            return Wire.Obj("result", Wire.Obj("attached", true), "session", token);
        }
        if (step != "cua.click") throw new AdapterError("Unknown Cua step.", -32602);
        var point = ParsePoint(args);
        WindowBinding binding;
        if (handle == null || !sessions.TryGetValue(handle, out binding))
            throw new AdapterError("cua.click needs a successful cua.attach in the same da run case.");
        try {
            WindowsTarget.Check(binding);
            return Wire.Obj("result", McpDriver.Run(binding, point), "session", handle);
        } catch {
            // A failed or uncertain click invalidates the binding. In particular
            // an optional step cannot silently continue clicking this window.
            sessions.Remove(handle);
            throw;
        }
    }

    private Map Request(string method, Map args) {
        switch (method) {
            case "plugin/manifest": return Manifest();
            case "step/validate":
                Validate(Wire.Field(args, "step") as string, Wire.Field(args, "args") as Map);
                return Wire.Obj("valid", true);
            case "step/run":
                var session = Wire.Field(args, "session") as Map;
                if ((Wire.Field(session, "kind") as string) != Kind)
                    throw new AdapterError("Cua steps require their case's plugin session.", -32602);
                return Run(Wire.Field(args, "step") as string, Wire.Field(args, "args") as Map,
                    Wire.Field(session, "handle") as string);
            case "session/close":
                var handle = Wire.Field(args, "handle") as string;
                if (handle != null) sessions.Remove(handle);
                return Wire.Obj();
            case "session/evidence": return Wire.Obj("files", new object[0]);
            case "session/snapshot": return Wire.Obj("snapshot", null);
            default: throw new AdapterError("Cua supports single-case da run only; this method is not available.", -32601);
        }
    }

    public static int Main() {
        var adapter = new Adapter();
        try {
            using (var output = new StreamWriter(Console.OpenStandardOutput(), new UTF8Encoding(false)))
            using (var input = new StreamReader(Console.OpenStandardInput(), new UTF8Encoding(false, true))) {
                string line;
                while ((line = Wire.Line(input, 1024 * 1024)) != null) {
                    Map request = Wire.Parse(line);
                    var id = Wire.Int(Wire.Field(request, "id"));
                    if (!id.HasValue || (Wire.Field(request, "jsonrpc") as string) != "2.0") return 2;
                    Map reply;
                    try {
                        reply = Wire.Obj("jsonrpc", "2.0", "id", id,
                            "result", adapter.Request(Wire.Field(request, "method") as string,
                                                      Wire.Field(request, "params") as Map));
                    } catch (AdapterError problem) {
                        reply = Error(id.Value, problem.Code, problem.Message);
                    } catch (Exception) {
                        // Paths, app content and downstream diagnostics are not protocol errors.
                        reply = Error(id.Value, -32000, "Cua adapter failed; check local setup and application state before repeating.");
                    }
                    output.WriteLine(Wire.Json(reply));
                    output.Flush();
                }
            }
            return 0;
        } catch (Exception) { return 2; }
    }

    private static Map Error(long id, int code, string message) {
        return Wire.Obj("jsonrpc", "2.0", "id", id, "error", Wire.Obj("code", code, "message", message));
    }
}
