using System;
using System.Collections.Generic;

using Map = System.Collections.Generic.Dictionary<string, object>;

// This executable links the adapter source but has a different entry point.
// The fake cannot be selected when the production adapter runs.
internal static class ContractTests {
    private static readonly WindowBinding Target = new WindowBinding(42, 83, "fixture.exe", 123, 12);
    private static readonly PointInFrame Point = new PointInFrame(10, 20, 100, 80);
    private const string Marker = "private upstream diagnostics must not be copied";
    private static int passed;

    private static Map Obj(params object[] pairs) { return Wire.Obj(pairs); }

    private static Map Capture() {
        // The prefix is a PNG signature and IHDR, exactly 100 x 80 pixels.
        return Obj("structuredContent", Obj("pid", 42, "window_id", 83,
            "screenshot_width", 100, "screenshot_height", 80, "screenshot_mime_type", "image/png",
            "capture_id", "test-unique-1", "window_title", Marker),
            "content", new[] { Obj("type", "image", "mimeType", "image/png", "data",
                "iVBORw0KGgoAAAANSUhEUgAAAGQAAABQ") });
    }

    private static Map Effect(string effect, string delivery) {
        return Obj("structuredContent", Obj("effect", effect, "route", "synthetic_events",
            "delivery", Obj("mode", delivery), "summary", Marker));
    }

    private static void Check(bool condition, string name) {
        if (!condition) throw new InvalidOperationException(name);
    }

    private static void Error(Action action, string message) {
        try { action(); }
        catch (AdapterError error) {
            Check(error.Message.Contains(message), "wrong error: " + error.Message);
            Check(!error.Message.Contains(Marker), "upstream diagnostics leaked");
            return;
        }
        throw new InvalidOperationException("operation should fail: " + message);
    }

    private static void Test(string name, Action body) {
        body();
        ++passed;
        Console.WriteLine("PASS " + name);
    }

    private static void RejectCapture(Action<Map> mutate, string reason) {
        var capture = Capture();
        mutate(capture);
        int n = 0;
        Error(() => BackgroundClick.Dispatch(Target, Point, () => {}, (tool, args) => {
            ++n;
            return capture;
        }), reason);
        Check(n == 1, "invalid capture must not dispatch a click");
    }

    public static int Main() {
        Test("closed manifest and schema", () => {
            var methods = (Map[])Adapter.Manifest()["steps"];
            Check(methods.Length == 2, "only attach and click may be exposed");
            foreach (var step in methods) Check(!(bool)step["allow_retry"], "no write retry");
            Error(() => Adapter.Validate("cua.click", Obj("at", Obj("x", 10, "y", 20),
                "frame", Obj("width", 100, "height", 80), "delivery_mode", "foreground")), "arguments");
            Error(() => Adapter.Validate("cua.click", Obj("at", Obj("x", 100, "y", 20),
                "frame", Obj("width", 100, "height", 80))), "outside");
            Error(() => Adapter.Validate("cua.click", Obj("at", Obj("x", 10.5, "y", 20),
                "frame", Obj("width", 100, "height", 80))), "arguments");
            Error(() => Adapter.Validate("cua.attach", Obj("pid", 0, "hwnd", 83)), "arguments");
            Error(() => new Adapter().Run("cua.click", Obj("at", Obj("x", 10, "y", 20),
                "frame", Obj("width", 100, "height", 80)), null), "cua.attach");
        });
        Test("exact identity, one capture and single background click", () => {
            var calls = new List<string>();
            var sent = BackgroundClick.Dispatch(Target, Point, () => calls.Add("verify"), (tool, args) => {
                calls.Add(tool);
                Check(Convert.ToInt64(args["pid"]) == 42 && Convert.ToInt64(args["window_id"]) == 83,
                    "exact target changed");
                if (tool == "get_window_state") {
                    Check(!(bool)args["include_accessibility_tree"] && (bool)args["include_screenshot"] &&
                        Convert.ToInt64(args["max_image_dimension"]) == 0 && !args.ContainsKey("screenshot_out_file"),
                        "capture is not private and unscaled");
                    return Capture();
                }
                Check((string)args["delivery_mode"] == "background" && (string)args["scope"] == "window" &&
                    (string)args["button"] == "left" && Convert.ToInt64(args["count"]) == 1 &&
                    (string)args["capture_id"] == "test-unique-1" &&
                    Convert.ToInt64(args["x"]) == 10 && Convert.ToInt64(args["y"]) == 20,
                    "wrong write arguments");
                return Effect("unverifiable", "background");
            });
            Check(string.Join(",", calls) == "get_window_state,verify,click", "click did not revalidate after capture");
            Check((string)sent["dispatch"] == "acknowledged" && !(bool)sent["application_verified"] &&
                !Wire.Json(sent).Contains(Marker), "delivery was confused with effect or leaked private content");
        });
        Test("mismatched capture source", () => RejectCapture(c => ((Map)c["structuredContent"])["pid"] = 456, "target"));
        Test("mismatched frame metadata", () => RejectCapture(c => ((Map)c["structuredContent"])["screenshot_width"] = 101, "frame"));
        Test("mismatched PNG dimensions", () => RejectCapture(c => ((Map[])c["content"])[0]["data"] =
            "iVBORw0KGgoAAAANSUhEUgAAAGQAAABP", "frame"));
        Test("missing capture token", () => RejectCapture(c => ((Map)c["structuredContent"]).Remove("capture_id"), "capture"));
        Test("missing image and arbitrary private diagnostics", () => RejectCapture(c => {
            c["isError"] = true;
            c["content"] = new[] { Obj("type", "text", "text", Marker) };
        }, "capture"));
        Test("window changed between capture and click", () => {
            int called = 0;
            Error(() => BackgroundClick.Dispatch(Target, Point,
                () => { throw new AdapterError("window identity changed"); },
                (tool, args) => { ++called; return Capture(); }), "identity");
            Check(called == 1, "stale window still clicked");
        });
        Test("refusal, stale capture, wrong transport and timeout never retry", () => {
            foreach (string scenario in new[] { "refused", "stale_capture", "global_input", "foreground", "timeout", "unknown" }) {
                int count = 0;
                Error(() => BackgroundClick.Dispatch(Target, Point, () => {}, (tool, args) => {
                    if (tool == "get_window_state") return Capture();
                    ++count;
                    if (scenario == "timeout") throw new AdapterError("Cua timed out");
                    if (scenario == "stale_capture") return Obj("isError", true, "structuredContent",
                        Obj("code", "capture_frame_mismatch", "detail", Marker));
                    if (scenario == "global_input") return Obj("structuredContent", Obj("effect", "unverifiable",
                        "route", "global_input", "delivery", Obj("mode", "background")));
                    return scenario == "refused" ? Effect("refused", "background") : Effect("unverifiable", scenario);
                }), "no retry");
                Check(count == 1, "click retried: " + scenario);
            }
        });
        Console.WriteLine("Contract cases passed: " + passed);
        return 0;
    }
}
