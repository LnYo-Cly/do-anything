using System;
using System.IO;
using System.Runtime.InteropServices;
using System.Text;
using Microsoft.Win32.SafeHandles;

internal sealed class WindowBinding {
    internal readonly uint Pid, Thread;
    internal readonly long Hwnd, Started;
    internal readonly string Executable;
    internal readonly WindowsTarget.Rect Bounds;

    internal WindowBinding(uint pid, long hwnd, string executable, long started, uint thread,
                           WindowsTarget.Rect bounds = default(WindowsTarget.Rect)) {
        Pid = pid; Hwnd = hwnd; Executable = executable; Started = started; Thread = thread; Bounds = bounds;
    }
}

internal static class WindowsTarget {
    [StructLayout(LayoutKind.Sequential)]
    internal struct Rect { internal int Left, Top, Right, Bottom; }

    internal static string LocalExe(string text, string setting) {
        string path;
        try {
            if (String.IsNullOrEmpty(text) || text.Length < 4 || text[1] != ':' ||
                !((text[0] >= 'A' && text[0] <= 'Z') || (text[0] >= 'a' && text[0] <= 'z')) ||
                (text[2] != '\\' && text[2] != '/'))
                throw new ArgumentException();
            path = Path.GetFullPath(text);
            if (new DriveInfo(Path.GetPathRoot(path)).DriveType != DriveType.Fixed ||
                !String.Equals(Path.GetExtension(path), ".exe", StringComparison.OrdinalIgnoreCase) ||
                !File.Exists(path)) throw new ArgumentException();
        } catch (Exception) {
            throw new AdapterError(setting + " must name an existing .exe on an absolute local fixed-drive path.");
        }
        return path;
    }

    internal static WindowBinding Probe(uint pid, long hwnd) {
        var h = new IntPtr(hwnd);
        uint actualPid;
        uint thread = GetWindowThreadProcessId(h, out actualPid);
        var className = new StringBuilder(256);
        Rect bounds;
        if (thread == 0 || actualPid != pid || GetAncestor(h, 2) != h || !IsWindowVisible(h) || IsIconic(h) ||
            GetClassName(h, className, className.Capacity) == 0 || !GetWindowRect(h, out bounds) ||
            bounds.Right <= bounds.Left || bounds.Bottom <= bounds.Top)
            throw new AdapterError("Cua needs that exact live, visible, non-minimized top-level window; no click sent.");
        // Only the tested native window family is admitted by this prototype.
        if (!className.ToString().StartsWith("WindowsForms10.Window.", StringComparison.Ordinal))
            throw new AdapterError("Cua background click prototype supports Windows Forms top-level windows only.");
        int cloaked;
        if (DwmGetWindowAttribute(h, 14, out cloaked, sizeof(int)) != 0 || cloaked != 0)
            throw new AdapterError("Cua cannot confirm the target is visible on this desktop; no click sent.");
        using (var process = OpenProcess(0x1000, false, pid)) { // PROCESS_QUERY_LIMITED_INFORMATION
            var image = new StringBuilder(32768);
            int size = image.Capacity;
            long creation, exit, kernel, user;
            uint exitCode;
            if (process.IsInvalid || !QueryFullProcessImageName(process, 0, image, ref size) ||
                !GetProcessTimes(process, out creation, out exit, out kernel, out user) || creation <= 0 ||
                !GetExitCodeProcess(process, out exitCode) || exitCode != 259 ||
                GetWindowThreadProcessId(h, out actualPid) != thread || actualPid != pid)
                throw new AdapterError("Cua could not confirm the attached window's live process identity; no click sent.");
            return new WindowBinding(pid, hwnd, Path.GetFullPath(image.ToString()), creation, thread, bounds);
        }
    }

    internal static WindowBinding Check(WindowBinding binding) {
        var live = Probe(binding.Pid, binding.Hwnd);
        if (live.Started != binding.Started || live.Thread != binding.Thread ||
            !String.Equals(live.Executable, binding.Executable, StringComparison.OrdinalIgnoreCase))
            throw new AdapterError("Cua target identity changed; attach a fresh target in a new case. No click sent.");
        return live;
    }

    [DllImport("user32.dll")] private static extern IntPtr GetAncestor(IntPtr hwnd, uint flags);
    [DllImport("user32.dll")] private static extern bool IsWindowVisible(IntPtr hwnd);
    [DllImport("user32.dll")] private static extern bool IsIconic(IntPtr hwnd);
    [DllImport("user32.dll")] private static extern bool GetWindowRect(IntPtr hwnd, out Rect result);
    [DllImport("user32.dll")] private static extern uint GetWindowThreadProcessId(IntPtr hwnd, out uint pid);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] private static extern int GetClassName(IntPtr hwnd, StringBuilder name, int size);
    [DllImport("dwmapi.dll")] private static extern int DwmGetWindowAttribute(IntPtr hwnd, uint attribute, out int value, int size);
    [DllImport("kernel32.dll")] private static extern SafeProcessHandle OpenProcess(uint access, bool inherit, uint pid);
    [DllImport("kernel32.dll", CharSet = CharSet.Unicode)] private static extern bool QueryFullProcessImageName(SafeProcessHandle process, uint flags, StringBuilder exe, ref int length);
    [DllImport("kernel32.dll")] private static extern bool GetProcessTimes(SafeProcessHandle process, out long creation, out long exit, out long kernel, out long user);
    [DllImport("kernel32.dll")] private static extern bool GetExitCodeProcess(SafeProcessHandle process, out uint code);
}

internal static class ProcessContainment {
    [StructLayout(LayoutKind.Sequential)]
    private struct Limits {
        internal long PerProcessTime, PerJobTime;
        internal uint Flags;
        internal UIntPtr MinWorkingSet, MaxWorkingSet;
        internal uint ActiveProcessLimit;
        internal UIntPtr Affinity;
        internal uint Priority, Scheduling;
        internal ulong ReadCount, WriteCount, OtherCount, ReadBytes, WriteBytes, OtherBytes;
        internal UIntPtr ProcessMemory, JobMemory, PeakProcessMemory, PeakJobMemory;
    }

    // The shell may kill the adapter at its outer deadline. A non-inherited
    // kill-on-close job owned by this process contains Cua and its UIA helper
    // even then. After assignment only the OS may close the handle, at exit.
    private static IntPtr job;
    internal static void Ensure() {
        if (job != IntPtr.Zero) return;
        IntPtr created = CreateJobObject(IntPtr.Zero, null);
        if (created == IntPtr.Zero) throw ContainmentError();
        var limits = new Limits { Flags = 0x2000 }; // JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
        if (!SetInformationJobObject(created, 9, ref limits, (uint)Marshal.SizeOf(typeof(Limits))) ||
            !AssignProcessToJobObject(created, GetCurrentProcess())) {
            CloseHandle(created);
            throw ContainmentError();
        }
        job = created;
    }

    private static AdapterError ContainmentError() {
        return new AdapterError("Cua adapter cannot contain its child processes in this Windows host; no click sent.");
    }

    [DllImport("kernel32.dll", CharSet = CharSet.Unicode)] private static extern IntPtr CreateJobObject(IntPtr attributes, string name);
    [DllImport("kernel32.dll")] private static extern bool SetInformationJobObject(IntPtr job, int infoClass, ref Limits limit, uint length);
    [DllImport("kernel32.dll")] private static extern bool AssignProcessToJobObject(IntPtr job, IntPtr process);
    [DllImport("kernel32.dll")] private static extern IntPtr GetCurrentProcess();
    [DllImport("kernel32.dll")] private static extern bool CloseHandle(IntPtr handle);
}
