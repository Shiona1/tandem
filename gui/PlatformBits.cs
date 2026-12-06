// Small platform helpers kept out of the form: ANSI cleaning, config.toml
// clipboard flags, autostart, native window bits and the diagnostics dialog.

using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.Drawing;
using System.Drawing.Drawing2D;
using System.Drawing.Imaging;
using System.IO;
using System.Runtime.InteropServices;
using System.Text;
using System.Text.RegularExpressions;
using System.Threading;
using System.Windows.Forms;
using Microsoft.Win32;
using Microsoft.Win32.SafeHandles;

namespace Tandem
{
    /// <summary>Native calls used by the borderless window and dark controls.</summary>
    internal static class Native
    {
        [DllImport("user32.dll")]
        private static extern bool ReleaseCapture();

        [DllImport("user32.dll")]
        private static extern IntPtr SendMessage(IntPtr hwnd, int msg, IntPtr wParam, IntPtr lParam);

        [DllImport("dwmapi.dll")]
        private static extern int DwmSetWindowAttribute(IntPtr hwnd, int attribute, ref int value, int size);

        [DllImport("uxtheme.dll", CharSet = CharSet.Unicode)]
        private static extern int SetWindowTheme(IntPtr hwnd, string appName, string idList);

        [DllImport("user32.dll")]
        private static extern uint GetDpiForWindow(IntPtr hwnd);

        [DllImport("user32.dll")]
        private static extern IntPtr GetForegroundWindow();

        [DllImport("user32.dll")]
        private static extern bool SetForegroundWindow(IntPtr hwnd);

        [DllImport("user32.dll")]
        private static extern bool BringWindowToTop(IntPtr hwnd);

        [DllImport("user32.dll")]
        private static extern uint GetWindowThreadProcessId(IntPtr hwnd, IntPtr processId);

        [DllImport("user32.dll")]
        private static extern bool AttachThreadInput(uint idAttach, uint idAttachTo, bool attach);

        [DllImport("kernel32.dll")]
        private static extern uint GetCurrentThreadId();

        [DllImport("user32.dll", CharSet = CharSet.Unicode)]
        private static extern uint RegisterWindowMessage(string message);

        [DllImport("user32.dll")]
        private static extern bool DestroyIcon(IntPtr icon);

        private const int WmNclButtonDown = 0x00A1;
        private const int HtCaption = 0x0002;

        /// <summary>Explorer broadcasts this when the taskbar is rebuilt.</summary>
        public static readonly uint TaskbarCreated = RegisterWindowMessage("TaskbarCreated");

        /// <summary>Starts a native window drag; works for borderless windows.</summary>
        public static void Drag(IntPtr hwnd)
        {
            try
            {
                ReleaseCapture();
                SendMessage(hwnd, WmNclButtonDown, (IntPtr)HtCaption, IntPtr.Zero);
            }
            catch (Exception error)
            {
                LogStore.Shared.Append("native: window drag failed: " + Errors.Describe(error));
            }
        }

        /// <summary>Effective DPI scale (1.0 at 96 DPI) for a live window.</summary>
        public static float WindowScale(Control control)
        {
            try
            {
                if (control != null && control.IsHandleCreated)
                {
                    uint dpi = GetDpiForWindow(control.Handle);
                    if (dpi >= 48) return dpi / 96f;
                }
            }
            catch (Exception error)
            {
                LogStore.Shared.Append("native: GetDpiForWindow failed: " + Errors.Describe(error));
            }
            try
            {
                if (control != null)
                {
                    using (Graphics graphics = control.CreateGraphics())
                    {
                        return graphics.DpiX / 96f;
                    }
                }
            }
            catch (Exception error)
            {
                LogStore.Shared.Append("native: DPI from Graphics failed: " + Errors.Describe(error));
            }
            return 1f;
        }

        /// <summary>Dark title bar / dark immersive mode, ignored on older Windows.</summary>
        public static void DarkWindow(Form form)
        {
            try
            {
                int enabled = Theme.IsDark ? 1 : 0;
                DwmSetWindowAttribute(form.Handle, 20, ref enabled, sizeof(int));
                DwmSetWindowAttribute(form.Handle, 19, ref enabled, sizeof(int));
                int rounded = 2;
                DwmSetWindowAttribute(form.Handle, 33, ref rounded, sizeof(int));
            }
            catch (Exception error)
            {
                LogStore.Shared.Append("native: dark window attributes failed: " + Errors.Describe(error));
            }
        }

        /// <summary>Best-effort foreground activation after a tray restore.</summary>
        public static void ForceForeground(IntPtr hwnd)
        {
            try
            {
                IntPtr foreground = GetForegroundWindow();
                uint foregroundThread = foreground == IntPtr.Zero ? 0 : GetWindowThreadProcessId(foreground, IntPtr.Zero);
                uint currentThread = GetCurrentThreadId();
                bool attached = foregroundThread != 0 && foregroundThread != currentThread;
                if (attached) AttachThreadInput(currentThread, foregroundThread, true);
                BringWindowToTop(hwnd);
                SetForegroundWindow(hwnd);
                if (attached) AttachThreadInput(currentThread, foregroundThread, false);
            }
            catch (Exception error)
            {
                LogStore.Shared.Append("native: force foreground failed: " + Errors.Describe(error));
            }
        }

        /// <summary>Destroys an HICON created by Bitmap.GetHicon.</summary>
        public static void DestroyIconHandle(IntPtr handle)
        {
            try
            {
                if (handle != IntPtr.Zero) DestroyIcon(handle);
            }
            catch (Exception error)
            {
                LogStore.Shared.Append("native: DestroyIcon failed: " + Errors.Describe(error));
            }
        }

        /// <summary>Dark scrollbars for classic TextBox controls on Windows 10+.</summary>
        public static void DarkScrollbars(Control control)
        {
            if (!Theme.IsDark) return;
            try { SetWindowTheme(control.Handle, "DarkMode_Explorer", null); }
            catch (Exception error)
            {
                LogStore.Shared.Append("native: dark scrollbars failed: " + Errors.Describe(error));
            }
        }
    }

    /// <summary>Strips terminal colour codes from daemon output.</summary>
    internal static class Ansi
    {
        private static readonly Regex Pattern = new Regex(
            "\x1B\\[[0-9;?]*[ -/]*[@-~]|\x1B\\][^\x07]*\x07|\x1B[@-_]",
            RegexOptions.Compiled);

        public static string Clean(string text)
        {
            if (string.IsNullOrEmpty(text)) return "";
            string clean = Pattern.Replace(text, "");
            clean = clean.Replace("\r", "").Trim();
            return clean;
        }
    }

    /// <summary>Thread-safe ring buffer for daemon stderr/stdout.</summary>
    internal sealed class LogStore
    {
        /// <summary>
        /// Process-wide sink. Startup code (before the form exists) and the
        /// platform helpers have no instance to write to; they share this one
        /// so a failure in a P/Invoke cleanup path still reaches the log dialog.
        /// </summary>
        public static readonly LogStore Shared = new LogStore();

        private readonly object gate = new object();
        private readonly Queue<string> lines = new Queue<string>();
        private const int MaxLines = 300;

        public void Append(string raw)
        {
            string line = Ansi.Clean(raw);
            if (line.Length == 0) return;
            lock (gate)
            {
                lines.Enqueue(line);
                while (lines.Count > MaxLines) lines.Dequeue();
            }
        }

        public string Text()
        {
            lock (gate)
            {
                StringBuilder text = new StringBuilder();
                foreach (string line in lines)
                {
                    text.Append(line);
                    text.Append("\r\n");
                }
                return text.ToString();
            }
        }

        public bool IsEmpty
        {
            get
            {
                lock (gate) return lines.Count == 0;
            }
        }
    }

    /// <summary>
    /// Stable description of an exception for the engine log. The runtime
    /// localizes exception messages and the repo keeps logs English, so only
    /// the type and the HRESULT are recorded.
    /// </summary>
    internal static class Errors
    {
        public static string Describe(Exception error)
        {
            if (error == null) return "unknown";
            return error.GetType().Name + " (0x" + error.HResult.ToString("x8") + ")";
        }
    }

    /// <summary>
    /// Windows job object that ties the engine's lifetime to the GUI.
    /// <c>JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE</c> makes the kernel terminate every
    /// process assigned to the job when the last handle to it closes. That covers
    /// the paths the GUI cannot handle itself: Task Manager kill, crash, logoff.
    /// A failure to create or assign the job is reported in the log but never
    /// stops the engine from starting.
    /// </summary>
    internal sealed class EngineJob : IDisposable
    {
        private const uint JobObjectLimitKillOnJobClose = 0x2000;
        private const int ExtendedLimitInformationClass = 9;

        private readonly LogStore log;
        private JobHandle handle;

        /// <summary>Creates the job lazily; <paramref name="log"/> may be null.</summary>
        public EngineJob(LogStore log)
        {
            this.log = log;
        }

        private void Log(string line)
        {
            if (log != null) log.Append(line);
        }

        /// <summary>
        /// Assigns an already started process to the job. Returns false when the
        /// job could not be created or the assignment was refused (for example
        /// under a restrictive parent job); the process then has to be stopped
        /// explicitly by the GUI.
        /// </summary>
        public bool Attach(Process process)
        {
            if (process == null) return false;
            if (!EnsureCreated()) return false;
            try
            {
                IntPtr job = handle.DangerousGetHandle();
                if (!AssignProcessToJobObject(job, process.Handle))
                {
                    Log("job: AssignProcessToJobObject failed, win32 error " + Marshal.GetLastWin32Error());
                    return false;
                }
                return true;
            }
            catch (Exception error)
            {
                Log("job: AssignProcessToJobObject threw: " + Errors.Describe(error));
                return false;
            }
        }

        private bool EnsureCreated()
        {
            if (handle != null && !handle.IsInvalid && !handle.IsClosed) return true;
            JobHandle created = new JobHandle();
            created.Initialize(CreateJobObject(IntPtr.Zero, null));
            if (created.IsInvalid)
            {
                Log("job: CreateJobObject failed, win32 error " + Marshal.GetLastWin32Error() +
                    " (engine will not be killed automatically if the GUI dies)");
                created.Dispose();
                return false;
            }

            JobObjectExtendedLimitInformation info = new JobObjectExtendedLimitInformation();
            info.BasicLimitInformation.LimitFlags = JobObjectLimitKillOnJobClose;
            bool ok = SetInformationJobObject(created.DangerousGetHandle(), ExtendedLimitInformationClass, ref info,
                Marshal.SizeOf(typeof(JobObjectExtendedLimitInformation)));
            if (!ok)
            {
                Log("job: SetInformationJobObject failed, win32 error " + Marshal.GetLastWin32Error() +
                    " (engine will not be killed automatically if the GUI dies)");
                created.Dispose();
                return false;
            }
            handle = created;
            return true;
        }

        /// <summary>
        /// Closes the job handle. With KILL_ON_JOB_CLOSE the kernel stops every
        /// process still assigned to the job.
        /// </summary>
        public void Dispose()
        {
            JobHandle current = handle;
            handle = null;
            if (current == null) return;
            try
            {
                current.Dispose();
            }
            catch (Exception error)
            {
                Log("job: close failed: " + Errors.Describe(error));
            }
        }

        [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
        private static extern IntPtr CreateJobObject(IntPtr securityAttributes, string name);

        [DllImport("kernel32.dll", SetLastError = true)]
        private static extern bool SetInformationJobObject(IntPtr job, int informationClass,
            ref JobObjectExtendedLimitInformation information, int length);

        [DllImport("kernel32.dll", SetLastError = true)]
        private static extern bool AssignProcessToJobObject(IntPtr job, IntPtr process);

        [DllImport("kernel32.dll", SetLastError = true)]
        private static extern bool CloseHandle(IntPtr handle);

        [StructLayout(LayoutKind.Sequential)]
        private struct JobObjectBasicLimitInformation
        {
            public long PerProcessUserTimeLimit;
            public long PerJobUserTimeLimit;
            public uint LimitFlags;
            public UIntPtr MinimumWorkingSetSize;
            public UIntPtr MaximumWorkingSetSize;
            public uint ActiveProcessLimit;
            public UIntPtr Affinity;
            public uint PriorityClass;
            public uint SchedulingClass;
        }

        [StructLayout(LayoutKind.Sequential)]
        private struct IoCounters
        {
            public ulong ReadOperationCount;
            public ulong WriteOperationCount;
            public ulong OtherOperationCount;
            public ulong ReadTransferCount;
            public ulong WriteTransferCount;
            public ulong OtherTransferCount;
        }

        [StructLayout(LayoutKind.Sequential)]
        private struct JobObjectExtendedLimitInformation
        {
            public JobObjectBasicLimitInformation BasicLimitInformation;
            public IoCounters IoInfo;
            public UIntPtr ProcessMemoryLimit;
            public UIntPtr JobMemoryLimit;
            public UIntPtr PeakProcessMemoryUsed;
            public UIntPtr PeakJobMemoryUsed;
        }

        private sealed class JobHandle : SafeHandleZeroOrMinusOneIsInvalid
        {
            public JobHandle()
                : base(true)
            {
            }

            internal void Initialize(IntPtr value)
            {
                base.SetHandle(value);
            }

            protected override bool ReleaseHandle()
            {
                return CloseHandle(handle);
            }
        }
    }

    /// <summary>Reads and surgically updates the small parts of config.toml we expose.</summary>
    internal static class ConfigFile
    {
        /// <summary>Applies one edit to the freshest bytes and reports success.</summary>
        private delegate bool Editor(string original, out string edited);

        /// <summary>Optional diagnostics sink; the GUI points this at its LogStore.</summary>
        public static LogStore Logger;

        /// <summary>Writes an English diagnostic line when a sink is attached.</summary>
        public static void Log(string message)
        {
            LogStore logger = Logger;
            if (logger != null) logger.Append(message);
        }

        public static string PathFor(string dataDir)
        {
            return Path.Combine(dataDir, "config.toml");
        }

        /// <summary>True when the daemon has already created config.toml.</summary>
        public static bool Exists(string dataDir)
        {
            try { return File.Exists(PathFor(dataDir)); }
            catch (Exception error)
            {
                Log("config: cannot check " + PathFor(dataDir) + ": " + Errors.Describe(error));
                return false;
            }
        }

        /// <summary>Reads boolean keys of a TOML section; missing file yields defaults.</summary>
        public static Dictionary<string, bool> ReadSection(string dataDir, string section)
        {
            Dictionary<string, bool> result = new Dictionary<string, bool>();
            try
            {
                string path = PathFor(dataDir);
                if (!File.Exists(path)) return result;
                string[] lines = File.ReadAllLines(path);
                string current = "";
                foreach (string raw in lines)
                {
                    string line = raw.Trim();
                    if (line.Length == 0 || line.StartsWith("#", StringComparison.Ordinal)) continue;
                    if (line.StartsWith("[", StringComparison.Ordinal) && line.EndsWith("]", StringComparison.Ordinal))
                    {
                        current = line.Substring(1, line.Length - 2).Trim();
                        continue;
                    }
                    if (!string.Equals(current, section, StringComparison.Ordinal)) continue;
                    int equals = line.IndexOf('=');
                    if (equals <= 0) continue;
                    string key = line.Substring(0, equals).Trim();
                    string value = line.Substring(equals + 1).Trim();
                    int comment = value.IndexOf('#');
                    if (comment >= 0) value = value.Substring(0, comment).Trim();
                    result[key] = string.Equals(value, "true", StringComparison.OrdinalIgnoreCase);
                }
            }
            catch (Exception error)
            {
                Log("config: cannot read section [" + section + "]: " + Errors.Describe(error));
            }
            return result;
        }

        /// <summary>Reads the optional files.download_dir override.</summary>
        public static string ReadDownloadDir(string dataDir)
        {
            try
            {
                string path = PathFor(dataDir);
                if (!File.Exists(path)) return null;
                string section = "";
                foreach (string raw in File.ReadAllLines(path))
                {
                    string line = raw.Trim();
                    if (line.StartsWith("[", StringComparison.Ordinal) && line.EndsWith("]", StringComparison.Ordinal))
                    {
                        section = line.Substring(1, line.Length - 2).Trim();
                        continue;
                    }
                    if (section != "files") continue;
                    int equals = line.IndexOf('=');
                    if (equals <= 0) continue;
                    if (!string.Equals(line.Substring(0, equals).Trim(), "download_dir",
                            StringComparison.Ordinal)) continue;
                    string value = line.Substring(equals + 1).Trim();
                    if (value.Length >= 2 && value[0] == '"' && value[value.Length - 1] == '"')
                    {
                        value = value.Substring(1, value.Length - 2);
                    }
                    value = value.Replace("\\\\", "\\");
                    return value.Length == 0 ? null : value;
                }
            }
            catch (Exception error)
            {
                Log("config: cannot read files.download_dir: " + Errors.Describe(error));
            }
            return null;
        }

        /// <summary>Reads the top-level role key, or an empty string when unset.</summary>
        public static string ReadRole(string dataDir)
        {
            try
            {
                string path = PathFor(dataDir);
                if (!File.Exists(path)) return "";
                foreach (string raw in File.ReadAllLines(path))
                {
                    string line = raw.Trim();
                    if (line.Length == 0 || line.StartsWith("#", StringComparison.Ordinal)) continue;
                    if (line.StartsWith("[", StringComparison.Ordinal)) break;
                    int equals = line.IndexOf('=');
                    if (equals <= 0) continue;
                    if (!string.Equals(line.Substring(0, equals).Trim(), "role", StringComparison.Ordinal)) continue;
                    string value = line.Substring(equals + 1).Trim();
                    int comment = value.IndexOf('#');
                    if (comment >= 0) value = value.Substring(0, comment).Trim();
                    value = value.Trim('"');
                    value = value.ToLowerInvariant();
                    if (value == "primary" || value == "secondary") return value;
                }
            }
            catch (Exception error)
            {
                Log("config: cannot read the role: " + Errors.Describe(error));
            }
            return "";
        }

        /// <summary>Reads the persisted UI theme ("light", "dark" or "system"), empty when unset.</summary>
        public static string ReadUiTheme(string dataDir)
        {
            string value = ReadString(dataDir, "ui", "theme");
            value = value == null ? "" : value.Trim('"').ToLowerInvariant();
            if (value == "light" || value == "dark" || value == "system") return value;
            return "";
        }

        /// <summary>Writes [ui] theme without disturbing any other key.</summary>
        public static bool SetUiTheme(string dataDir, string mode)
        {
            if (mode != "light" && mode != "dark" && mode != "system") return false;
            return SetString(dataDir, "ui", "theme", mode);
        }

        /// <summary>Writes files.download_dir; the engine rejects an empty or relative path.</summary>
        public static bool SetDownloadDir(string dataDir, string path)
        {
            return SetString(dataDir, "files", "download_dir", path ?? "");
        }

        private static string ReadString(string dataDir, string section, string key)
        {
            try
            {
                string path = PathFor(dataDir);
                if (!File.Exists(path)) return "";
                string current = "";
                foreach (string raw in File.ReadAllLines(path))
                {
                    string line = raw.Trim();
                    if (line.Length == 0 || line.StartsWith("#", StringComparison.Ordinal)) continue;
                    if (line.StartsWith("[", StringComparison.Ordinal) && line.EndsWith("]", StringComparison.Ordinal))
                    {
                        current = line.Substring(1, line.Length - 2).Trim();
                        continue;
                    }
                    if (!string.Equals(current, section, StringComparison.Ordinal)) continue;
                    int equals = line.IndexOf('=');
                    if (equals <= 0) continue;
                    if (!string.Equals(line.Substring(0, equals).Trim(), key, StringComparison.Ordinal)) continue;
                    string value = line.Substring(equals + 1).Trim();
                    int comment = value.IndexOf('#');
                    if (comment >= 0) value = value.Substring(0, comment).Trim();
                    if (value.Length >= 2 && value[0] == '"' && value[value.Length - 1] == '"')
                    {
                        value = value.Substring(1, value.Length - 2);
                    }
                    return value;
                }
            }
            catch (Exception error)
            {
                Log("config: cannot read [" + section + "] " + key + ": " + Errors.Describe(error));
            }
            return "";
        }

        private static bool SetString(string dataDir, string section, string key, string value)
        {
            string raw = "\"" + EscapeToml(value) + "\"";
            return Edit(dataDir, section + "." + key, delegate(string original, out string edited)
            {
                edited = ReplaceRawValue(original, section, key, raw);
                return edited != null;
            });
        }

        /// <summary>
        /// Cross-process, read-under-lock edit. The daemon writes config.toml
        /// too (layout, role and migrations), so a plain read-modify-write can
        /// silently roll back a change made between our read and our write.
        /// Every attempt takes config.lock, re-reads the freshest bytes, and
        /// changes only the requested key. IOException (a replace happening at
        /// the same moment) is retried five times with a short backoff.
        /// The daemon does not take this lock today; the re-read is what keeps
        /// its changes when it rewrites the file while we are not looking.
        /// </summary>
        private static bool Edit(string dataDir, string operation, Editor editor)
        {
            string path = PathFor(dataDir);
            for (int attempt = 1; attempt <= 5; attempt++)
            {
                FileStream gate = null;
                try
                {
                    gate = AcquireLock(dataDir);
                    if (gate == null)
                    {
                        Log("config: " + operation + " skipped: config.lock is still held");
                        return false;
                    }
                    if (!File.Exists(path)) return false;
                    string original = File.ReadAllText(path);
                    string edited;
                    if (!editor(original, out edited)) return false;
                    if (string.Equals(original, edited, StringComparison.Ordinal)) return true;
                    WriteAtomic(path, edited);
                    return true;
                }
                catch (IOException error)
                {
                    Log("config: " + operation + " attempt " + attempt + " hit an I/O race: " + Errors.Describe(error));
                }
                catch (UnauthorizedAccessException error)
                {
                    Log("config: " + operation + " denied: " + Errors.Describe(error));
                    return false;
                }
                catch (Exception error)
                {
                    Log("config: " + operation + " failed: " + Errors.Describe(error));
                    return false;
                }
                finally
                {
                    if (gate != null)
                    {
                        try { gate.Dispose(); }
                        catch (Exception error) { Log("config: lock close failed: " + Errors.Describe(error)); }
                    }
                }
                Thread.Sleep(40 * attempt);
            }
            Log("config: " + operation + " gave up after 5 attempts");
            return false;
        }

        /// <summary>
        /// Takes <c>config.lock</c> next to the file. The lock only serialises
        /// writers that agree on it (another GUI or a future daemon); its second
        /// job is to make the edit window explicit and short.
        /// </summary>
        private static FileStream AcquireLock(string dataDir)
        {
            try
            {
                Directory.CreateDirectory(dataDir);
                string path = Path.Combine(dataDir, "config.lock");
                return new FileStream(path, FileMode.OpenOrCreate, FileAccess.ReadWrite, FileShare.None, 1, FileOptions.None);
            }
            catch (IOException error)
            {
                Log("config: lock busy: " + Errors.Describe(error));
                return null;
            }
            catch (UnauthorizedAccessException error)
            {
                Log("config: lock denied: " + Errors.Describe(error));
                return null;
            }
        }

        /// <summary>Writes through a temp file so a crash never leaves half a config.</summary>
        private static void WriteAtomic(string path, string text)
        {
            string tmp = path + ".gui.tmp";
            File.WriteAllText(tmp, text, new UTF8Encoding(false));
            if (!File.Exists(path))
            {
                TryDelete(tmp);
                throw new IOException("config.toml disappeared before the write");
            }
            string backup = path + ".gui.bak";
            try
            {
                File.Replace(tmp, path, backup);
            }
            catch (Exception error)
            {
                // File.Replace needs the destination to stay put for the whole
                // call; a daemon writing at the same instant can break it.
                // Copying is not atomic but preserves every byte we just read.
                Log("config: atomic replace failed, falling back to copy: " + Errors.Describe(error));
                File.Copy(tmp, path, true);
                TryDelete(tmp);
            }
            finally
            {
                TryDelete(backup);
            }
        }

        private static void TryDelete(string path)
        {
            try
            {
                if (File.Exists(path)) File.Delete(path);
            }
            catch (Exception error)
            {
                Log("config: cannot delete " + path + ": " + Errors.Describe(error));
            }
        }


        /// <summary>
        /// Replaces one key inside one section without touching any other line
        /// or changing the file's newline style. Returns null when the text is
        /// malformed in a way that makes a safe edit impossible.
        /// </summary>
        private static string ReplaceRawValue(string text, string section, string key, string rawValue)
        {
            if (text == null) return null;
            // Split on LF only: a CRLF line then keeps its CR on the line and is
            // rebuilt as CRLF when we join with LF. The daemon writes LF while
            // an older GUI wrote CRLF, so real files are mixed.
            string newline = "\n";
            bool trailingNewline = text.EndsWith("\n", StringComparison.Ordinal);
            string[] split = text.Split(new string[] { newline }, StringSplitOptions.None);
            int count = split.Length;
            if (trailingNewline && count > 0) count--;
            List<string> lines = new List<string>();
            for (int i = 0; i < count; i++)
            {
                string line = split[i];
                if (line.EndsWith("\r", StringComparison.Ordinal)) line = line.Substring(0, line.Length - 1);
                lines.Add(line);
            }

            int sectionStart = -1;
            int sectionEnd = lines.Count;
            bool inside = false;
            for (int i = 0; i < lines.Count; i++)
            {
                string line = lines[i].Trim();
                if (line.Length == 0 || line.StartsWith("#", StringComparison.Ordinal)) continue;
                if (line.StartsWith("[", StringComparison.Ordinal) && line.EndsWith("]", StringComparison.Ordinal))
                {
                    if (inside)
                    {
                        sectionEnd = i;
                        break;
                    }
                    string name = line.Substring(1, line.Length - 2).Trim();
                    if (string.Equals(name, section, StringComparison.Ordinal))
                    {
                        sectionStart = i;
                        inside = true;
                    }
                }
            }

            string newLine = key + " = " + rawValue;
            bool appendedSection = false;
            if (sectionStart < 0)
            {
                // The file exists but has no [ui] section yet. Appending is safe;
                // creating a brand-new config is not (the daemon owns defaults).
                if (lines.Count > 0 && lines[lines.Count - 1].Trim().Length != 0) lines.Add("");
                lines.Add("[" + section + "]");
                lines.Add(newLine);
                appendedSection = true;
            }
            else
            {
                bool replaced = false;
                for (int i = sectionStart + 1; i < sectionEnd; i++)
                {
                    string line = lines[i].Trim();
                    if (line.Length == 0 || line.StartsWith("#", StringComparison.Ordinal)) continue;
                    int equals = line.IndexOf('=');
                    if (equals <= 0) continue;
                    if (!string.Equals(line.Substring(0, equals).Trim(), key, StringComparison.Ordinal)) continue;
                    string indent = lines[i].Substring(0, lines[i].Length - lines[i].TrimStart().Length);
                    lines[i] = indent + newLine;
                    replaced = true;
                    break;
                }
                if (!replaced) lines.Insert(sectionStart + 1, newLine);
            }

            StringBuilder result = new StringBuilder();
            for (int i = 0; i < lines.Count; i++)
            {
                if (i > 0) result.Append(newline);
                result.Append(lines[i]);
            }
            if (trailingNewline || appendedSection) result.Append(newline);
            return result.ToString();
        }

        /// <summary>
        /// Sets the top-level role, keeping every other section intact. The GUI
        /// never creates config.toml: the daemon seeds it with full defaults.
        /// Returns false when the file is absent or cannot be written safely.
        /// </summary>
        public static bool SetRole(string dataDir, string role)
        {
            if (role != "primary" && role != "secondary") return false;
            string raw = "\"" + role + "\"";
            return Edit(dataDir, "role", delegate(string original, out string edited)
            {
                edited = ReplaceTopLevelValue(original, "role", raw);
                return edited != null;
            });
        }

        /// <summary>
        /// Replaces a key before the first section (the document root) without
        /// touching any other line or changing the newline style.
        /// </summary>
        private static string ReplaceTopLevelValue(string text, string key, string rawValue)
        {
            if (text == null) return null;
            // Same mixed-newline handling as ReplaceRawValue.
            string newline = "\n";
            bool trailingNewline = text.EndsWith("\n", StringComparison.Ordinal);
            string[] split = text.Split(new string[] { newline }, StringSplitOptions.None);
            int count = split.Length;
            if (trailingNewline && count > 0) count--;
            List<string> lines = new List<string>();
            for (int i = 0; i < count; i++)
            {
                string line = split[i];
                if (line.EndsWith("\r", StringComparison.Ordinal)) line = line.Substring(0, line.Length - 1);
                lines.Add(line);
            }

            int firstSection = lines.Count;
            int match = -1;
            for (int i = 0; i < lines.Count; i++)
            {
                string line = lines[i].Trim();
                if (line.Length == 0 || line.StartsWith("#", StringComparison.Ordinal)) continue;
                if (line.StartsWith("[", StringComparison.Ordinal) && line.EndsWith("]", StringComparison.Ordinal))
                {
                    firstSection = i;
                    break;
                }
                int equals = line.IndexOf('=');
                if (equals <= 0) continue;
                if (!string.Equals(line.Substring(0, equals).Trim(), key, StringComparison.Ordinal)) continue;
                match = i;
                break;
            }

            string newLine = key + " = " + rawValue;
            bool appended = false;
            if (match >= 0)
            {
                string indent = lines[match].Substring(0, lines[match].Length - lines[match].TrimStart().Length);
                lines[match] = indent + newLine;
            }
            else
            {
                lines.Insert(firstSection, newLine);
                // A top-level key must not run into the first section header.
                if (firstSection < lines.Count - 1) lines.Insert(firstSection + 1, "");
                appended = true;
            }

            StringBuilder result = new StringBuilder();
            for (int i = 0; i < lines.Count; i++)
            {
                if (i > 0) result.Append(newline);
                result.Append(lines[i]);
            }
            if (trailingNewline || appended) result.Append(newline);
            return result.ToString();
        }

        private static string EscapeToml(string value)
        {
            if (value == null) return "";
            return value.Replace("\\", "\\\\").Replace("\"", "\\\"");
        }

        /// <summary>
        /// Rewrites one boolean in a section. Returns false when the file is
        /// absent or cannot be parsed safely; the caller then keeps showing the
        /// previous state.
        /// </summary>
        public static bool SetBool(string dataDir, string section, string key, bool value)
        {
            string raw = value ? "true" : "false";
            return Edit(dataDir, section + "." + key, delegate(string original, out string edited)
            {
                edited = ReplaceRawValue(original, section, key, raw);
                return edited != null;
            });
        }
    }

    /// <summary>Per-user autostart through HKCU\...\Run.</summary>
    internal static class Autostart
    {
        private const string RunKey = @"Software\Microsoft\Windows\CurrentVersion\Run";
        private const string ValueName = "Tandem";

        public static bool IsEnabled()
        {
            try
            {
                object value = Registry.GetValue(@"HKEY_CURRENT_USER\" + RunKey, ValueName, null);
                return value is string && ((string)value).Length > 0;
            }
            catch (Exception error)
            {
                LogStore.Shared.Append("autostart: cannot read the Run key: " + Errors.Describe(error));
                return false;
            }
        }

        public static bool Set(bool enabled)
        {
            try
            {
                using (RegistryKey key = Registry.CurrentUser.CreateSubKey(RunKey))
                {
                    if (key == null) return false;
                    if (enabled)
                    {
                        key.SetValue(ValueName, "\"" + Application.ExecutablePath + "\" --hidden", RegistryValueKind.String);
                    }
                    else
                    {
                        key.DeleteValue(ValueName, false);
                    }
                }
                return true;
            }
            catch (Exception error)
            {
                LogStore.Shared.Append("autostart: cannot update the Run key: " + Errors.Describe(error));
                return false;
            }
        }
    }

    /// <summary>One-time tray hint flag. Registry keeps config writes out of the picture.</summary>
    internal static class TrayPrefs
    {
        private const string KeyPath = @"Software\Tandem\Tray";
        private const string ValueName = "HintShown";

        public static bool HintShown
        {
            get
            {
                try
                {
                    object value = Registry.GetValue(@"HKEY_CURRENT_USER\" + KeyPath, ValueName, 0);
                    return value is int && (int)value != 0;
                }
                catch (Exception error)
                {
                    LogStore.Shared.Append("tray: cannot read the hint flag: " + Errors.Describe(error));
                    return false;
                }
            }
        }

        public static void MarkHintShown()
        {
            try
            {
                using (RegistryKey key = Registry.CurrentUser.CreateSubKey(KeyPath))
                {
                    if (key != null) key.SetValue(ValueName, 1, RegistryValueKind.DWord);
                }
            }
            catch (Exception error)
            {
                LogStore.Shared.Append("tray: cannot save the hint flag: " + Errors.Describe(error));
            }
        }
    }

    /// <summary>
    /// One-time firewall offer. The per-user installer cannot add a rule
    /// without elevation, so the first installed launch asks once and lets the
    /// existing elevated helper do the work.
    /// </summary>
    internal static class FirewallPrefs
    {
        private const string KeyPath = @"Software\Tandem\Firewall";
        private const string ValueName = "Prompted";

        public static bool Prompted
        {
            get
            {
                try
                {
                    object value = Registry.GetValue(@"HKEY_CURRENT_USER\" + KeyPath, ValueName, 0);
                    return value is int && (int)value != 0;
                }
                catch (Exception error)
                {
                    LogStore.Shared.Append("firewall: cannot read the prompt flag: " + Errors.Describe(error));
                    return false;
                }
            }
        }

        public static void MarkPrompted()
        {
            try
            {
                using (RegistryKey key = Registry.CurrentUser.CreateSubKey(KeyPath))
                {
                    if (key != null) key.SetValue(ValueName, 1, RegistryValueKind.DWord);
                }
            }
            catch (Exception error)
            {
                LogStore.Shared.Append("firewall: cannot save the prompt flag: " + Errors.Describe(error));
            }
        }

        /// <summary>
        /// Clears the one-time offer flag after a cancelled or failed elevation so
        /// a later launch can offer the rule again. A missing value is fine.
        /// </summary>
        public static void ClearPrompted()
        {
            try
            {
                using (RegistryKey key = Registry.CurrentUser.OpenSubKey(KeyPath, true))
                {
                    if (key != null) key.DeleteValue(ValueName, false);
                }
            }
            catch (Exception error)
            {
                LogStore.Shared.Append("firewall: cannot clear the prompt flag: " + Errors.Describe(error));
            }
        }
    }

    /// <summary>Builds the normal and error tray icons from the executable icon.</summary>
    internal static class TrayIconFactory
    {
        public static void Create(out Icon normal, out Icon error)
        {
            Icon source = null;
            try { source = Icon.ExtractAssociatedIcon(Application.ExecutablePath); }
            catch (Exception iconError)
            {
                LogStore.Shared.Append("tray: cannot extract the app icon: " + Errors.Describe(iconError));
            }
            if (source == null) source = SystemIcons.Application;
            try
            {
                normal = Make(source, false);
                error = Make(source, true);
            }
            finally
            {
                if (source != null && source != SystemIcons.Application) source.Dispose();
            }
        }

        private static Icon Make(Icon source, bool error)
        {
            using (Bitmap bitmap = new Bitmap(16, 16, PixelFormat.Format32bppArgb))
            {
                using (Graphics graphics = Graphics.FromImage(bitmap))
                {
                    graphics.Clear(Color.Transparent);
                    graphics.SmoothingMode = SmoothingMode.AntiAlias;
                    graphics.InterpolationMode = InterpolationMode.HighQualityBicubic;
                    if (source != null) graphics.DrawIcon(source, new Rectangle(0, 0, 16, 16));
                    if (error)
                    {
                        using (SolidBrush dot = new SolidBrush(Theme.Danger))
                        {
                            graphics.FillEllipse(dot, 10, 10, 5, 5);
                        }
                    }
                }
                IntPtr handle = bitmap.GetHicon();
                try
                {
                    using (Icon temporary = Icon.FromHandle(handle))
                    {
                        return (Icon)temporary.Clone();
                    }
                }
                finally
                {
                    Native.DestroyIconHandle(handle);
                }
            }
        }
    }

    /// <summary>
    /// Owner scale and device-pixel conversion for dialogs that are laid out by
    /// hand. They cannot rely on WinForms autoscaling: AutoScaleMode.Font
    /// rescales a fixed ClientSize by the font ratio, which is how text used to
    /// get clipped at 150 %.
    /// </summary>
    internal static class DialogMetrics
    {
        /// <summary>The owner's manual canvas scale, or its raw DPI scale.</summary>
        public static float ScaleFor(Form owner)
        {
            MainForm main = owner as MainForm;
            if (main != null) return main.UiScale;
            return Native.WindowScale(owner);
        }

        /// <summary>Logical design pixels to device pixels, rounded once.</summary>
        public static int Px(int logical, float scale)
        {
            if (scale <= 1.001f) return logical;
            return (int)Math.Round(logical * scale);
        }

        /// <summary>Working area of the monitor the dialog will open on.</summary>
        public static Rectangle WorkingArea(Form owner)
        {
            try
            {
                if (owner != null && owner.IsHandleCreated)
                {
                    Screen screen = Screen.FromControl(owner);
                    if (screen != null) return screen.WorkingArea;
                }
            }
            catch (Exception error)
            {
                LogStore.Shared.Append("dialog: cannot resolve the working area: " + Errors.Describe(error));
            }
            return Screen.PrimaryScreen == null
                ? new Rectangle(0, 0, 1024, 768)
                : Screen.PrimaryScreen.WorkingArea;
        }
    }

    /// <summary>
    /// Theme-aware confirmation dialog used for destructive actions. Geometry is
    /// measured from the actual text and built directly in device pixels at the
    /// owner's scale, so a long question or a 150 % monitor cannot clip the body.
    /// </summary>
    internal sealed class ConfirmDialog : Form
    {
        private const int PadLogical = 24;
        private const int ContentLogical = 372;

        private bool dragging;
        private Point dragOffset;

        private ConfirmDialog(string title, string message, string confirmText, ButtonKind confirmKind,
            float scale, Rectangle workingArea)
        {
            if (scale < 0.5f || scale > 4f) scale = 1f;

            AutoScaleMode = AutoScaleMode.None;
            AutoScaleDimensions = new SizeF(96f, 96f);
            FormBorderStyle = FormBorderStyle.None;
            StartPosition = FormStartPosition.CenterParent;
            BackColor = Theme.Card;
            ForeColor = Theme.Ink;
            ShowInTaskbar = false;
            DoubleBuffered = true;
            Font = Theme.Body;

            int pad = DialogMetrics.Px(PadLogical, scale);
            int gap = DialogMetrics.Px(14, scale);
            int buttonHeight = DialogMetrics.Px(36, scale);
            int buttonGap = DialogMetrics.Px(8, scale);
            int buttonPad = DialogMetrics.Px(44, scale);

            int content = DialogMetrics.Px(ContentLogical, scale);
            int maxContent = Math.Max(DialogMetrics.Px(200, scale),
                Math.Min(DialogMetrics.Px(560, scale), workingArea.Width - pad * 4));
            int ceiling = Math.Max(DialogMetrics.Px(200, scale), workingArea.Height - pad * 2);

            Size titleSize;
            Size bodySize;
            int titleHeight;
            int bodyHeight;
            int clientWidth;
            int clientHeight;
            for (;;)
            {
                titleSize = Measure(title, Theme.H2, content);
                bodySize = Measure(message, Theme.Body, content);
                titleHeight = Math.Max(titleSize.Height + DialogMetrics.Px(2, scale),
                    DialogMetrics.Px(24, scale));
                bodyHeight = Math.Max(bodySize.Height + DialogMetrics.Px(2, scale),
                    DialogMetrics.Px(20, scale));
                clientWidth = pad * 2 + content;
                clientHeight = pad + titleHeight + gap + bodyHeight + DialogMetrics.Px(16, scale) +
                    buttonHeight + pad;
                if (clientHeight <= ceiling || content >= maxContent) break;
                content = Math.Min(maxContent, content + DialogMetrics.Px(48, scale));
            }
            if (clientHeight > ceiling)
            {
                // Last resort: keep both buttons reachable and clip the body
                // rather than pushing the actions off the screen.
                LogStore.Shared.Append("dialog: message is taller than the monitor; clipping the body");
                bodyHeight = Math.Max(DialogMetrics.Px(20, scale), bodyHeight - (clientHeight - ceiling));
                clientHeight = ceiling;
            }
            ClientSize = new Size(clientWidth, clientHeight);

            Label titleLabel = Theme.MakeLabel(title, Theme.H2, Theme.Ink, Theme.Card,
                pad, pad, content, titleHeight);
            titleLabel.TextAlign = ContentAlignment.TopLeft;
            titleLabel.MouseDown += HeaderMouseDown;
            titleLabel.MouseMove += HeaderMouseMove;
            titleLabel.MouseUp += delegate { dragging = false; };
            Controls.Add(titleLabel);
            MouseDown += HeaderMouseDown;
            MouseMove += HeaderMouseMove;
            MouseUp += delegate { dragging = false; };

            Label body = Theme.MakeLabel(message, Theme.Body, Theme.Muted, Theme.Card,
                pad, pad + titleHeight + gap, content, bodyHeight);
            body.TextAlign = ContentAlignment.TopLeft;
            Controls.Add(body);

            int confirmWidth = Math.Max(DialogMetrics.Px(130, scale),
                MeasureButton(confirmText) + buttonPad);
            int cancelWidth = Math.Max(DialogMetrics.Px(120, scale),
                MeasureButton("Отмена") + buttonPad);
            int buttonTop = clientHeight - pad - buttonHeight;
            int confirmLeft = clientWidth - pad - confirmWidth;
            int cancelLeft = confirmLeft - buttonGap - cancelWidth;
            if (cancelLeft < pad) cancelLeft = pad;

            RoundedButton cancel = new RoundedButton();
            cancel.Kind = ButtonKind.Secondary;
            cancel.Text = "Отмена";
            cancel.Size = new Size(cancelWidth, buttonHeight);
            cancel.Location = new Point(cancelLeft, buttonTop);
            cancel.SurfaceColor = Theme.Card;
            cancel.Click += delegate { DialogResult = DialogResult.Cancel; Close(); };
            Controls.Add(cancel);

            RoundedButton confirm = new RoundedButton();
            confirm.Kind = confirmKind;
            confirm.Text = confirmText;
            confirm.Size = new Size(confirmWidth, buttonHeight);
            confirm.Location = new Point(confirmLeft, buttonTop);
            confirm.SurfaceColor = Theme.Card;
            confirm.Click += delegate { DialogResult = DialogResult.OK; Close(); };
            Controls.Add(confirm);

            KeyPreview = true;
            KeyDown += delegate(object sender, KeyEventArgs e)
            {
                if (e.KeyCode == Keys.Escape) { DialogResult = DialogResult.Cancel; Close(); }
            };
            Shown += delegate { cancel.Focus(); };
        }

        /// <summary>Measures a wrapped paragraph in device pixels at the dialog DPI.</summary>
        private static Size Measure(string text, Font font, int width)
        {
            string value = text == null ? "" : text;
            int usable = width < 1 ? 1 : width;
            return TextRenderer.MeasureText(value, font, new Size(usable, 20000),
                TextFormatFlags.WordBreak | TextFormatFlags.NoPrefix);
        }

        /// <summary>Natural width of a button label, without wrapping.</summary>
        private static int MeasureButton(string text)
        {
            string value = text == null ? "" : text;
            return TextRenderer.MeasureText(value, Theme.SmallBold, new Size(400, 20),
                TextFormatFlags.NoPadding | TextFormatFlags.SingleLine | TextFormatFlags.NoPrefix).Width;
        }

        /// <summary>Shows the dialog and returns true only for the destructive choice.</summary>
        public static bool Ask(Form owner, string title, string message, string confirmText)
        {
            return Ask(owner, title, message, confirmText, ButtonKind.Danger);
        }

        /// <summary>
        /// Same dialog with an explicit confirm style: destructive actions use
        /// Danger, a permission request uses Primary.
        /// </summary>
        public static bool Ask(Form owner, string title, string message, string confirmText, ButtonKind confirmKind)
        {
            bool ownerVisible = owner != null && owner.Visible;
            float scale = DialogMetrics.ScaleFor(owner);
            // Size the dialog for the screen it will be centered on: a hidden
            // owner must not shrink it for a different monitor.
            Rectangle area = ownerVisible
                ? DialogMetrics.WorkingArea(owner)
                : Screen.FromPoint(Cursor.Position).WorkingArea;
            using (ConfirmDialog dialog = new ConfirmDialog(title, message, confirmText, confirmKind, scale, area))
            {
                if (!ownerVisible)
                {
                    dialog.StartPosition = FormStartPosition.CenterScreen;
                    dialog.Shown += delegate { Native.ForceForeground(dialog.Handle); };
                }
                return dialog.ShowDialog(ownerVisible ? owner : null) == DialogResult.OK;
            }
        }

        protected override CreateParams CreateParams
        {
            get
            {
                CreateParams parameters = base.CreateParams;
                parameters.ClassStyle |= 0x20000; // CS_DROPSHADOW
                return parameters;
            }
        }

        protected override void OnResize(EventArgs e)
        {
            base.OnResize(e);
            if (Width <= 0 || Height <= 0) return;
            using (GraphicsPath path = Theme.Round(new RectangleF(0, 0, Width, Height), 12))
            {
                Region old = Region;
                Region = new Region(path);
                if (old != null) old.Dispose();
            }
        }

        protected override void OnHandleCreated(EventArgs e)
        {
            base.OnHandleCreated(e);
            Native.DarkWindow(this);
        }

        private void HeaderMouseDown(object sender, MouseEventArgs e)
        {
            if (e.Button != MouseButtons.Left) return;
            dragging = true;
            dragOffset = e.Location;
        }

        private void HeaderMouseMove(object sender, MouseEventArgs e)
        {
            if (!dragging) return;
            Point screen = ((Control)sender).PointToScreen(e.Location);
            Location = new Point(screen.X - dragOffset.X, screen.Y - dragOffset.Y);
        }
    }

    /// <summary>
    /// Read-only diagnostics log in the same visual language as the window.
    /// Laid out in device pixels from the owner's scale so the box and its
    /// buttons stay reachable at 150 % and on small working areas.
    /// </summary>
    internal sealed class LogDialog : Form
    {
        private readonly TextBox box;
        private bool dragging;
        private Point dragOffset;

        public LogDialog(string log, float scale, Rectangle area)
        {
            if (scale < 0.5f || scale > 4f) scale = 1f;
            if (area.Width <= 0 || area.Height <= 0)
                area = Screen.PrimaryScreen == null ? new Rectangle(0, 0, 1024, 768) : Screen.PrimaryScreen.WorkingArea;

            AutoScaleMode = AutoScaleMode.None;
            AutoScaleDimensions = new SizeF(96f, 96f);
            FormBorderStyle = FormBorderStyle.None;
            StartPosition = FormStartPosition.CenterParent;
            BackColor = Theme.Bg;
            ForeColor = Theme.Text;
            ShowInTaskbar = false;
            DoubleBuffered = true;
            Font = Theme.Body;

            int pad = DialogMetrics.Px(24, scale);
            int headerHeight = DialogMetrics.Px(54, scale);
            int buttonHeight = DialogMetrics.Px(36, scale);
            int buttonGap = DialogMetrics.Px(8, scale);
            int buttonPad = DialogMetrics.Px(44, scale);
            int width = Math.Min(DialogMetrics.Px(720, scale),
                Math.Max(DialogMetrics.Px(380, scale), area.Width - pad * 2));
            int height = Math.Min(DialogMetrics.Px(480, scale),
                Math.Max(DialogMetrics.Px(260, scale), area.Height - pad * 2));
            ClientSize = new Size(width, height);

            Panel header = new Panel();
            header.Location = new Point(0, 0);
            header.Size = new Size(width, headerHeight);
            header.BackColor = Theme.Bg;
            header.MouseDown += HeaderMouseDown;
            header.MouseMove += HeaderMouseMove;
            header.MouseUp += delegate { dragging = false; };
            Controls.Add(header);

            int closeWidth = DialogMetrics.Px(38, scale);
            int closeHeight = DialogMetrics.Px(30, scale);
            int headerTextWidth = Math.Max(DialogMetrics.Px(120, scale),
                width - pad * 2 - closeWidth - DialogMetrics.Px(16, scale));

            Label title = Theme.MakeLabel("Журнал движка", Theme.H3, Theme.Text, Theme.Bg,
                pad, DialogMetrics.Px(10, scale), headerTextWidth, DialogMetrics.Px(24, scale));
            title.MouseDown += HeaderMouseDown;
            title.MouseMove += HeaderMouseMove;
            title.MouseUp += delegate { dragging = false; };
            header.Controls.Add(title);

            Label hint = Theme.MakeLabel("Вывод tandem.exe без ANSI-кодов", Theme.Meta, Theme.Faint,
                Theme.Bg, pad, DialogMetrics.Px(34, scale), headerTextWidth,
                DialogMetrics.Px(16, scale));
            header.Controls.Add(hint);

            WindowButton close = new WindowButton();
            close.Icon = Glyph.Close;
            close.CloseStyle = true;
            close.Size = new Size(closeWidth, closeHeight);
            close.Location = new Point(width - DialogMetrics.Px(12, scale) - closeWidth,
                DialogMetrics.Px(12, scale));
            close.Click += delegate { Close(); };
            header.Controls.Add(close);

            int boxLeft = pad;
            int boxTop = headerHeight + DialogMetrics.Px(12, scale);
            int boxWidth = width - pad * 2;
            int buttonTop = height - pad - buttonHeight;
            int boxHeight = buttonTop - DialogMetrics.Px(16, scale) - boxTop;
            if (boxHeight < DialogMetrics.Px(80, scale)) boxHeight = DialogMetrics.Px(80, scale);

            box = new TextBox();
            box.Multiline = true;
            box.ReadOnly = true;
            box.ScrollBars = ScrollBars.Both;
            box.WordWrap = false;
            box.BorderStyle = BorderStyle.None;
            box.BackColor = Theme.CardAlt;
            box.ForeColor = Theme.Ink;
            box.Font = Theme.Mono;
            box.Location = new Point(boxLeft, boxTop);
            box.Size = new Size(boxWidth, boxHeight);
            box.Text = string.IsNullOrEmpty(log) ? "Журнал пуст." : log;
            box.Select(box.TextLength, 0);
            Controls.Add(box);

            Panel logBorder = new Panel();
            logBorder.Location = new Point(boxLeft - 1, boxTop - 1);
            logBorder.Size = new Size(boxWidth + 2, boxHeight + 2);
            logBorder.BackColor = Theme.Border;
            logBorder.SendToBack();
            Controls.Add(logBorder);

            int doneWidth = Math.Max(DialogMetrics.Px(120, scale),
                MeasureButton("Закрыть", scale, buttonPad));
            int copyWidth = Math.Max(DialogMetrics.Px(132, scale),
                MeasureButton("Копировать", scale, buttonPad));
            int doneLeft = width - pad - doneWidth;
            int copyLeft = doneLeft - buttonGap - copyWidth;
            if (copyLeft < pad) copyLeft = pad;

            RoundedButton copy = new RoundedButton();
            copy.Kind = ButtonKind.Ghost;
            copy.Text = "Копировать";
            copy.Icon = Glyph.Files;
            copy.Size = new Size(copyWidth, buttonHeight);
            copy.Location = new Point(copyLeft, buttonTop);
            copy.SurfaceColor = Theme.Bg;
            copy.Click += delegate
            {
                try { Clipboard.SetText(box.Text); }
                catch (Exception error)
                {
                    LogStore.Shared.Append("log dialog: cannot copy the log: " + Errors.Describe(error));
                }
            };
            Controls.Add(copy);

            RoundedButton done = new RoundedButton();
            done.Kind = ButtonKind.Secondary;
            done.Text = "Закрыть";
            done.Size = new Size(doneWidth, buttonHeight);
            done.Location = new Point(doneLeft, buttonTop);
            done.SurfaceColor = Theme.Bg;
            done.Click += delegate { Close(); };
            Controls.Add(done);

            KeyPreview = true;
            KeyDown += delegate(object sender, KeyEventArgs e)
            {
                if (e.KeyCode == Keys.Escape) Close();
            };
            Shown += delegate { box.Focus(); };
        }

        private static int MeasureButton(string text, float scale, int buttonPad)
        {
            if (scale < 0.5f || scale > 4f) scale = 1f;
            string value = text == null ? "" : text;
            int measured = TextRenderer.MeasureText(value, Theme.SmallBold, new Size(400, 20),
                TextFormatFlags.NoPadding | TextFormatFlags.SingleLine | TextFormatFlags.NoPrefix).Width;
            return measured + buttonPad;
        }

        protected override void OnHandleCreated(EventArgs e)
        {
            base.OnHandleCreated(e);
            Native.DarkWindow(this);
            Native.DarkScrollbars(box);
        }

        protected override void OnPaint(PaintEventArgs e)
        {
            base.OnPaint(e);
            using (Pen pen = new Pen(Theme.Border))
            {
                e.Graphics.DrawRectangle(pen, 0, 0, Width - 1, Height - 1);
            }
        }

        private void HeaderMouseDown(object sender, MouseEventArgs e)
        {
            if (e.Button != MouseButtons.Left) return;
            dragging = true;
            dragOffset = e.Location;
        }

        private void HeaderMouseMove(object sender, MouseEventArgs e)
        {
            if (!dragging) return;
            Point screen = ((Control)sender).PointToScreen(e.Location);
            Location = new Point(screen.X - dragOffset.X, screen.Y - dragOffset.Y);
        }
    }
}
