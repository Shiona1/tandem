// Entry point. The GUI is a single application: it extracts the embedded
// tandem.exe once and talks to it over the loopback control API.
//
// --demo  renders deterministic fake state and never starts the engine or
//         touches %APPDATA%; --screen=<home|devices|files|settings> picks the
//         initial page for screenshots; --theme=light|dark|system is a
//         session-only override (used by demo screenshots). --hidden starts
//         with the window in the tray. None are default.

using System;
using System.Reflection;
using System.Threading;
using System.Windows.Forms;

[assembly: AssemblyVersion("0.3.1.0")]
[assembly: AssemblyFileVersion("0.3.1.0")]
[assembly: AssemblyTitle("Tandem")]
[assembly: AssemblyProduct("Tandem")]
[assembly: AssemblyDescription("Two machines, one desk")]

namespace Tandem
{
    internal static class Program
    {
        private static Mutex singleInstance;
        private static bool singleInstanceOwned;
        private static bool singleInstanceReleased;
        private static EventWaitHandle showEvent;
        private const string ShowEventName = "TandemApp.ShowWindow";

        private static void SignalExistingInstance()
        {
            for (int i = 0; i < 30; i++)
            {
                try
                {
                    using (EventWaitHandle handle = EventWaitHandle.OpenExisting(ShowEventName))
                    {
                        handle.Set();
                        return;
                    }
                }
                catch (Exception error)
                {
                    LogStore.Shared.Append("startup: cannot open the show event yet: " + Errors.Describe(error));
                }
                Thread.Sleep(100);
            }
        }

        /// <summary>
        /// Releases the single-instance mutex before a planned restart. Safe to
        /// call more than once and from the final cleanup path.
        /// </summary>
        internal static void ReleaseSingleInstance()
        {
            if (singleInstance == null || !singleInstanceOwned || singleInstanceReleased) return;
            try
            {
                singleInstance.ReleaseMutex();
                singleInstanceReleased = true;
                singleInstanceOwned = false;
            }
            catch (Exception error)
            {
                LogStore.Shared.Append("startup: cannot release the single-instance mutex: " + Errors.Describe(error));
            }
        }

        [STAThread]
        private static void Main(string[] args)
        {
            bool demo = false;
            bool demoSecondary = false;
            bool demoMore = false;
            bool noEngine = false;
            string dataDir = null;
            string screen = "home";
            string role = null;
            string theme = null;
            string demoEmpty = "";
            bool demoFocus = false;
            bool hidden = false;
            foreach (string arg in args)
            {
                if (string.Equals(arg, "--demo", StringComparison.OrdinalIgnoreCase)) demo = true;
                if (string.Equals(arg, "--demo-secondary", StringComparison.OrdinalIgnoreCase)) { demo = true; demoSecondary = true; }
                if (string.Equals(arg, "--demo-more", StringComparison.OrdinalIgnoreCase)) { demo = true; demoMore = true; }
                if (string.Equals(arg, "--demo-focus", StringComparison.OrdinalIgnoreCase)) demoFocus = true;
                if (string.Equals(arg, "--hidden", StringComparison.OrdinalIgnoreCase)) hidden = true;
                if (arg.StartsWith("--demo-empty=", StringComparison.OrdinalIgnoreCase))
                {
                    demo = true;
                    demoEmpty = arg.Substring("--demo-empty=".Length).Trim().ToLowerInvariant();
                }
                if (string.Equals(arg, "--no-engine", StringComparison.OrdinalIgnoreCase)) noEngine = true;
                if (string.Equals(arg, "--primary", StringComparison.OrdinalIgnoreCase)) role = "primary";
                if (string.Equals(arg, "--secondary", StringComparison.OrdinalIgnoreCase)) role = "secondary";
                if (arg.StartsWith("--data-dir=", StringComparison.OrdinalIgnoreCase))
                {
                    dataDir = arg.Substring("--data-dir=".Length).Trim('"');
                }
                if (arg.StartsWith("--screen=", StringComparison.OrdinalIgnoreCase))
                {
                    screen = arg.Substring("--screen=".Length).Trim().ToLowerInvariant();
                }
                if (arg.StartsWith("--theme=", StringComparison.OrdinalIgnoreCase))
                {
                    theme = arg.Substring("--theme=".Length).Trim().ToLowerInvariant();
                }
            }

            try
            {
                if (!demo && string.IsNullOrEmpty(dataDir))
                {
                    bool created;
                    singleInstance = new Mutex(true, "TandemApp.SingleInstance", out created);
                    if (!created)
                    {
                        // Ask the existing instance to restore and get out of the
                        // way silently. A second engine must never start.
                        SignalExistingInstance();
                        return;
                    }
                    singleInstanceOwned = true;
                    showEvent = new EventWaitHandle(false, EventResetMode.AutoReset, ShowEventName);
                }

                Application.EnableVisualStyles();
                Application.SetCompatibleTextRenderingDefault(false);
                MainForm form = new MainForm(demo, demoSecondary, demoMore, noEngine, dataDir, role, screen, theme, demoEmpty, demoFocus, hidden);
                if (showEvent != null)
                {
                    Thread listener = new Thread(delegate()
                    {
                        while (true)
                        {
                            try
                            {
                                if (!showEvent.WaitOne()) break;
                            }
                            catch (Exception error)
                            {
                                LogStore.Shared.Append("startup: show-event wait failed: " + Errors.Describe(error));
                                break;
                            }
                            try
                            {
                                form.RestoreFromSecondLaunch();
                            }
                            catch (Exception error)
                            {
                                LogStore.Shared.Append("startup: cannot restore the window: " + Errors.Describe(error));
                            }
                        }
                    });
                    listener.IsBackground = true;
                    listener.Start();
                }
                Application.Run(form);
            }
            catch (Exception error)
            {
                MessageBox.Show(
                    "Tandem не смог запустить окно.\n\n" + error.Message,
                    "Tandem", MessageBoxButtons.OK, MessageBoxIcon.Error);
            }
            finally
            {
                ReleaseSingleInstance();
                if (showEvent != null)
                {
                    try { showEvent.Dispose(); }
                    catch (Exception error) { LogStore.Shared.Append("startup: show-event dispose failed: " + Errors.Describe(error)); }
                    showEvent = null;
                }
                if (singleInstance != null)
                {
                    try { singleInstance.Dispose(); }
                    catch (Exception error) { LogStore.Shared.Append("startup: mutex dispose failed: " + Errors.Describe(error)); }
                    singleInstance = null;
                }
            }
        }
    }
}
