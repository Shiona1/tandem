// The Tandem window. One borderless form, four screens, one state machine.
// All live data comes from the local control API; files are dropped on the
// Files screen and sent with the `send` command.

using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.Drawing;
using System.Drawing.Drawing2D;
using System.IO;
using System.Reflection;
using System.Security.Cryptography;
using System.Text;
using System.Threading;
using System.Windows.Forms;

namespace Tandem
{
    internal sealed class MainForm : Form
    {
        private const int WindowWidth = 980;
        private const int WindowHeight = 760;
        private const int TitleHeight = 56;
        private const int NavWidth = Theme.SidebarWidth;
        private const int CardX = Theme.PageMargin;
        private const int CardW = WindowWidth - NavWidth - Theme.PageMargin * 2;

        /// <summary>How long a freshly started engine may take to answer on control.port.</summary>
        private const int EngineReadyTimeoutMs = 8000;

        /// <summary>Step of the readiness ping loop; the engine writes control.port late.</summary>
        private const int EngineReadyStepMs = 150;

        /// <summary>Spawn attempts before the GUI stops retrying and waits for the user.</summary>
        private const int EngineMaxAttempts = 5;

        /// <summary>Restart delays after a failed attempt, in seconds, then the last value repeats.</summary>
        private static readonly int[] EngineRetryDelays = new int[] { 2, 4, 8, 30, 30 };

        private readonly bool demo;
        private readonly bool demoMore;
        private readonly bool noEngine;
        private readonly string initialScreen;
        private readonly string demoEmpty;
        private readonly bool demoFocus;
        private readonly bool initialHidden;
        private readonly string dataDir;
        private readonly string appDir;
        private readonly string exePath;
        private readonly ControlClient control;
        private readonly DemoEngine demoEngine;
        private readonly LogStore log = LogStore.Shared;
        private readonly System.Windows.Forms.Timer pollTimer;
        private readonly System.Windows.Forms.Timer animTimer;
        private readonly List<Segmented> layoutSegments = new List<Segmented>();

        /// <summary>Role passed on the command line, or null when it came from the config.</summary>
        private readonly string explicitRole;

        private float uiScale = 1f;

        /// <summary>
        /// AutoScaleMode.None is deliberate: the whole form is scaled once from
        /// the design canvas by <see cref="uiScale"/>, then every runtime
        /// position uses the same S()/ScaleNew pair. Doing both an automatic
        /// DPI autoscale and S() multiplied positions twice at 125 %.
        /// </summary>
        private bool scaleApplied;
        private string role = "primary";
        private Process daemon;
        private EngineJob engineJob;
        private bool engineOnline;
        private bool engineAdopted;
        private bool engineStarting;
        private DateTime engineStartingSince = DateTime.MinValue;
        private bool engineFatal;
        private int engineAttempts;
        private int engineGeneration;

        /// <summary>Consecutive polls in which a live child did not answer on control.port.</summary>
        private int engineSilentPolls;

        /// <summary>Short human reason for the last engine failure, empty while healthy.</summary>
        private string engineFailure = "";

        /// <summary>Detail shown under the reason and written to the log (exit code, stderr).</summary>
        private string engineFailureDetail = "";

        /// <summary>Text of the last failure toast; a repeated failure must not re-toast.</summary>
        private string engineFailureShown = "";

        /// <summary>Why the resolved engine was refused, when verification failed.</summary>
        private string engineResolveError = "";

        /// <summary>One-time notice from the engine verification, shown after the window exists.</summary>
        private string engineNotice = "";

        /// <summary>A user-requested shutdown is in flight; do not auto-restart.</summary>
        private bool engineStopping;

        /// <summary>The user stopped the engine on purpose; the poll must not restart it.</summary>
        private bool engineStoppedByUser;

        /// <summary>The one-time firewall offer was considered for this launch.</summary>
        private bool firewallPromptChecked;

        /// <summary>Role from the command line still has to be written to config.toml.</summary>
        private bool rolePersistPending;
        private DateTime nextRolePersistAttempt = DateTime.MinValue;

        /// <summary>Last lines the engine wrote to stderr; read after an unexpected exit.</summary>
        private volatile string engineStderrTail = "";

        private string engineMessage = "Запускаю движок…";
        private DateTime nextEngineAttempt = DateTime.MinValue;
        private bool pollBusy;
        private bool commandBusy;
        private bool shuttingDown;
        private bool suppressClipboardWrite;
        private bool suppressAutostartWrite;
        private bool suppressThemeChange;

        private Snapshot state = new Snapshot();
        private string awaitingName;
        private DateTime awaitingSince;
        private bool awaiting;

        /// <summary>
        /// Engine error text that was already present when the current wait began.
        /// A different non-empty value means the daemon has just reported a failed
        /// attempt (TCP refused, pairing denied) after connect() returned OK.
        /// </summary>
        private string awaitingStartError = "";
        private string code = "";
        private int codeSeconds;
        private bool codeVisible;
        private bool moreOpen;
        private int searchPhase;
        private string devicesSignature = "";
        private bool didInitialJump;

        // chrome
        private Pill enginePill;
        private WindowButton minimizeButton;
        private WindowButton closeButton;
        private Label sidebarVersion;
        private RoundedPanel toast;
        private Label toastLabel;
        private StatusDot toastDot;
        private DateTime toastUntil = DateTime.MinValue;
        private NotifyIcon trayIcon;
        private ContextMenuStrip trayMenu;
        private Icon trayNormalIcon;
        private Icon trayErrorIcon;
        private bool trayHintShown;
        private string trayError = "";
        private string lastTrayError = "";
        private bool exiting;

        // navigation
        private Panel content;
        private NavItem[] navItems;
        private Panel[] screens;
        private int activeScreen;

        // home
        private Panel home;
        private RoundedPanel statusCard;
        private Label homeDevice;
        private Label homeStatus;
        private Label homePeer;
        private Label homeMetaLeft;
        private Label homeMetaRight;
        private StatusDot homeDot;
        private RoundedButton homeAction;
        private Segmented homeLayout;
        private Label homeLayoutHint;
        private RoundedPanel pendingCard;
        private Label pendingTitle;
        private Label pendingSub;
        private Label pendingFingerprint;
        private RoundedButton pendingApprove;
        private RoundedButton pendingDeny;
        private RoundedPanel codeCard;
        private Label codeCaption;
        private Label codeSub;
        private RoundedButton codeButton;
        private RoundedButton codeMore;
        private Control moreDivider;
        private List<Control> primaryMore = new List<Control>();
        private List<Control> secondaryMore = new List<Control>();
        private Label primaryCodeLabel;
        private TextBox manualHost;
        private TextBox manualCode;
        private Label manualStatus;
        private Metric statRtt;
        private Metric statClipboard;
        private Metric statTransfers;

        // devices
        private Panel devicesBody;
        private RoundedButton refreshButton;

        // files
        private Panel files;
        private DropZone dropZone;
        private Label dropTitle;
        private Label dropSub;
        private Label saveDirLabel;
        private bool localDrag;
        private RoundedPanel transfersCard;
        private TransferRow[] transferRows;
        private Label transfersCount;
        private Label transfersEmpty;

        // settings
        private Label settingsLayoutHint;
        private Label settingsLayoutTitle;
        private Segmented settingsLayout;
        private Segmented roleSegmented;
        private Segmented themeSegmented;
        private bool suppressRoleChange;
        private Toggle clipTextToggle;
        private Toggle clipFilesToggle;
        private Label clipHint;
        private Toggle autostart;
        private Label autostartStatus;
        private Label diagInfo;

        public MainForm(bool demo, bool demoSecondary, bool demoMore, bool noEngine, string dataDirOverride, string initialRole, string initialScreen, string initialTheme, string demoEmpty, bool demoFocus, bool initialHidden)
        {
            this.demo = demo;
            this.demoMore = demoMore;
            this.noEngine = noEngine;
            this.initialScreen = initialScreen == null ? "home" : initialScreen;
            this.demoEmpty = demoEmpty == null ? "" : demoEmpty;
            this.demoFocus = demoFocus;
            this.initialHidden = initialHidden;
            this.explicitRole = initialRole;
            string resolvedDir = string.IsNullOrEmpty(dataDirOverride)
                ? Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.ApplicationData), "Tandem")
                : dataDirOverride;
            try
            {
                dataDir = Path.GetFullPath(resolvedDir);
            }
            catch (Exception error)
            {
                // A relative --data-dir still has to reach the engine verbatim;
                // the path is only used for local files, never on the wire.
                log.Append("config: cannot normalise the data directory: " + Errors.Describe(error));
                dataDir = resolvedDir;
            }
            appDir = AppDomain.CurrentDomain.BaseDirectory;
            ConfigFile.Logger = log;

            // The theme must be fixed before any custom control reads a token.
            string themeMode = "light";
            if (demo)
            {
                string overridden = Environment.GetEnvironmentVariable("TANDEM_DEMO_THEME");
                if (overridden == "dark" || overridden == "light" || overridden == "system") themeMode = overridden;
                else if (initialTheme == "dark" || initialTheme == "light" || initialTheme == "system") themeMode = initialTheme;
            }
            else
            {
                string sessionTheme = Environment.GetEnvironmentVariable("TANDEM_UI_THEME");
                if (sessionTheme == "dark" || sessionTheme == "light" || sessionTheme == "system")
                {
                    themeMode = sessionTheme;
                    Environment.SetEnvironmentVariable("TANDEM_UI_THEME", null);
                }
                else if (initialTheme == "dark" || initialTheme == "light" || initialTheme == "system") themeMode = initialTheme;
                else
                {
                    string saved = ConfigFile.ReadUiTheme(dataDir);
                    if (saved.Length > 0) themeMode = saved;
                }
            }
            Theme.Configure(themeMode);

            if (demo)
            {
                demoEngine = new DemoEngine(demoSecondary, this.demoEmpty);
                control = null;
                exePath = null;
                role = demoSecondary ? "secondary" : "primary";
            }
            else
            {
                demoEngine = null;
                control = new ControlClient(dataDir, log);
                exePath = noEngine ? null : ResolveDaemon();
                role = initialRole;
                if (role == null) role = ReadConfiguredRole();
                else PersistCommandLineRole();
            }

            Text = "Tandem";
            FormBorderStyle = FormBorderStyle.None;
            StartPosition = FormStartPosition.CenterScreen;
            AutoScaleDimensions = new SizeF(96f, 96f);
            AutoScaleMode = AutoScaleMode.None;
            ClientSize = new Size(WindowWidth, WindowHeight);
            BackColor = Theme.Bg;
            ForeColor = Theme.Ink;
            Font = Theme.Body;
            DoubleBuffered = true;
            KeyPreview = true;

            BuildUi();
            LoadLocalPreferences();

            pollTimer = new System.Windows.Forms.Timer();
            pollTimer.Interval = 700;
            pollTimer.Tick += delegate { OnPollTick(); };
            pollTimer.Start();

            animTimer = new System.Windows.Forms.Timer();
            animTimer.Interval = 650;
            animTimer.Tick += delegate { OnAnimTick(); };
            animTimer.Start();

            FormClosing += OnFormClosing;
            Resize += delegate
            {
                if (!exiting && WindowState == FormWindowState.Minimized) HideToTray();
            };
            // Autostart must not flash a window or a taskbar button before the
            // first hide. Opacity 0 plus ShowInTaskbar=false keeps OnShown (and
            // therefore the engine start) working without anything visible.
            if (initialHidden)
            {
                Opacity = 0;
                ShowInTaskbar = false;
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

        protected override void OnHandleCreated(EventArgs e)
        {
            base.OnHandleCreated(e);
            uiScale = Native.WindowScale(this);
            // Demo/QA hook: the design canvas must be checked at 125 % even on a
            // 100 % monitor. Production windows always use the real DPI.
            if (demo)
            {
                string forced = Environment.GetEnvironmentVariable("TANDEM_DEMO_SCALE");
                float parsed;
                if (!string.IsNullOrEmpty(forced) &&
                    float.TryParse(forced, System.Globalization.NumberStyles.Float,
                        System.Globalization.CultureInfo.InvariantCulture, out parsed) &&
                    parsed >= 1f && parsed <= 3f)
                {
                    uiScale = parsed;
                }
            }
            // One manual scale of the whole design canvas. Everything built by
            // BuildUi is laid out in 980x760 logical pixels; runtime positions
            // use S() and freshly built rows use ScaleNew/DeviceRow(uiScale),
            // so nothing is multiplied twice.
            if (!scaleApplied)
            {
                scaleApplied = true;
                if (uiScale > 1.001f)
                {
                    try { Scale(new SizeF(uiScale, uiScale)); }
                    catch (Exception error) { log.Append("ui: DPI scale failed: " + Errors.Describe(error)); }
                }
            }
            Native.DarkWindow(this);
        }

        protected override void OnShown(EventArgs e)
        {
            base.OnShown(e);
            if (!demo) uiScale = Native.WindowScale(this);
            // No user resizing: lock the canvas at the scaled design size.
            MinimumSize = new Size(ClientSize.Width, ClientSize.Height);
            int start = 0;
            if (initialScreen == "devices") start = 1;
            else if (initialScreen == "files") start = 2;
            else if (initialScreen == "settings") start = 3;
            ShowScreen(start);

            if (demo)
            {
                engineOnline = true;
                engineMessage = "Демо-режим";
                ApplyState(demoEngine.Current);
                UpdateEnginePill();
                if (demoMore)
                {
                    SetMoreOpen(true);
                }
            }
            else
            {
                UpdateEnginePill();
                if (engineNotice.Length > 0)
                {
                    log.Append("engine: " + engineNotice);
                    ShowToast(engineNotice, Theme.Warn);
                    engineNotice = "";
                }
                if (!noEngine) StartDaemon();
                RequestStatus();
                BeginInvoke(new Action(delegate
                {
                    if (IsDisposed) return;
                    ApplyEmptyState();
                }));
            }

            if (demoFocus)
            {
                Activate();
                if (activeScreen == 0 && codeButton != null) codeButton.Focus();
                else if (activeScreen == 3 && themeSegmented != null) themeSegmented.Focus();
            }

            if (initialHidden)
            {
                if (trayIcon != null)
                {
                    HideToTray();
                }
                else
                {
                    // No tray icon: hiding would strand the process.
                    Show();
                }
                // Opacity=0 turned the window into a layered one. Restore
                // normal painting after the first hide, otherwise every repaint
                // goes through UpdateLayeredWindow and ClearType is lost.
                Opacity = 1;
                AllowTransparency = false;
            }
        }

        protected override void OnPaint(PaintEventArgs e)
        {
            base.OnPaint(e);
            using (Pen pen = new Pen(Theme.Border))
            {
                e.Graphics.DrawRectangle(pen, 0, 0, Width - 1, Height - 1);
            }
        }

        /// <summary>Set by the second-launch listener; read on the UI thread.</summary>
        private volatile bool showRequested;

        protected override void WndProc(ref Message m)
        {
            // Hide from the tray instead of running the taskbar minimize
            // animation. Win+Down, the system menu and "Minimize" all send
            // SC_MINIMIZE; the custom title-bar button calls HideToTray itself.
            const int WM_SYSCOMMAND = 0x0112;
            const int SC_MINIMIZE = 0xF020;
            if (trayIcon != null && m.Msg == WM_SYSCOMMAND &&
                (m.WParam.ToInt32() & 0xFFF0) == SC_MINIMIZE)
            {
                HideToTray();
                return;
            }
            if (Native.TaskbarCreated != 0 && m.Msg == (int)Native.TaskbarCreated && trayIcon != null)
            {
                try
                {
                    trayIcon.Visible = false;
                    trayIcon.Visible = true;
                    UpdateTrayState();
                }
                catch (Exception error)
                {
                    log.Append("tray: cannot recreate the icon after TaskbarCreated: " + Errors.Describe(error));
                }
            }
            base.WndProc(ref m);
        }

        /// <summary>Logical DIPs to current physical pixels for runtime layout.</summary>
        private int S(int value)
        {
            if (uiScale <= 1.001f) return value;
            return (int)Math.Round(value * uiScale);
        }

        /// <summary>
        /// The manual canvas scale, used by dialogs that are laid out by hand so
        /// they follow the same one-scale rule as this window.
        /// </summary>
        internal float UiScale
        {
            get { return uiScale > 0.5f ? uiScale : 1f; }
        }

        /// <summary>Scales a control tree built after the form's initial DPI pass.</summary>
        private void ScaleNew(Control control)
        {
            if (control == null || uiScale <= 1.001f) return;
            control.Scale(new SizeF(uiScale, uiScale));
        }

        /// <summary>Product identity from the single assembly version.</summary>
        private static string AppVersionText()
        {
            Version version = Assembly.GetExecutingAssembly().GetName().Version;
            if (version == null) return "Tandem";
            return "Tandem " + version.Major + "." + version.Minor + "." + version.Build;
        }

        // ------------------------------------------------------------------
        // Chrome
        // ------------------------------------------------------------------

        private void BuildUi()
        {
            TitleChrome titleBar = new TitleChrome();
            titleBar.Location = new Point(0, 0);
            titleBar.Size = new Size(WindowWidth, TitleHeight);
            Controls.Add(titleBar);
            MouseDrag.Attach(titleBar, this);

            LogoPanel logo = new LogoPanel();
            logo.BackColor = Theme.Sidebar;
            logo.Size = new Size(26, 26);
            logo.Location = new Point(22, 15);
            titleBar.Controls.Add(logo);
            MouseDrag.Attach(logo, this);

            Label wordmark = Theme.MakeLabel("Tandem", Theme.Wordmark, Theme.Ink, Theme.Sidebar, 58, 17, 92, 24);
            titleBar.Controls.Add(wordmark);
            MouseDrag.Attach(wordmark, this);

            closeButton = new WindowButton();
            closeButton.Icon = Glyph.Close;
            closeButton.CloseStyle = true;
            closeButton.Location = new Point(WindowWidth - 50, 13);
            closeButton.Click += delegate
            {
                if (trayIcon != null) HideToTray();
                else Close();
            };
            titleBar.Controls.Add(closeButton);

            minimizeButton = new WindowButton();
            minimizeButton.Icon = Glyph.Minus;
            minimizeButton.Location = new Point(WindowWidth - 90, 13);
            minimizeButton.Click += delegate
            {
                if (trayIcon != null) HideToTray();
                else WindowState = FormWindowState.Minimized;
            };
            titleBar.Controls.Add(minimizeButton);

            enginePill = new Pill();
            enginePill.SurfaceColor = Theme.Sidebar;
            enginePill.Size = new Size(160, 24);
            enginePill.Location = new Point(minimizeButton.Left - 178, 16);
            enginePill.ShowDot = true;
            titleBar.Controls.Add(enginePill);
            MouseDrag.Attach(enginePill, this);
            SetEnginePill(engineMessage, false, RoleTone.Neutral);

            SidePanel sidebar = new SidePanel();
            sidebar.Location = new Point(0, TitleHeight);
            sidebar.Size = new Size(NavWidth, WindowHeight - TitleHeight);
            Controls.Add(sidebar);

            string[] labels = new string[] { "Главная", "Устройства", "Файлы", "Настройки" };
            Glyph[] icons = new Glyph[] { Glyph.Home, Glyph.Devices, Glyph.Files, Glyph.Gear };
            navItems = new NavItem[labels.Length];
            for (int i = 0; i < labels.Length; i++)
            {
                NavItem item = new NavItem();
                item.Icon = icons[i];
                item.Text = labels[i];
                item.Location = new Point(12, 28 + i * 48);
                item.Size = new Size(188, 44);
                int index = i;
                item.Click += delegate { ShowScreen(index); };
                sidebar.Controls.Add(item);
                navItems[i] = item;
            }

            sidebarVersion = Theme.MakeLabel(AppVersionText(), Theme.Meta, Theme.Muted, Theme.Sidebar, 24, 648, 170, 18);
            sidebar.Controls.Add(sidebarVersion);

            content = new Panel();
            content.Location = new Point(NavWidth, TitleHeight);
            content.Size = new Size(WindowWidth - NavWidth, WindowHeight - TitleHeight);
            content.BackColor = Theme.Bg;
            Controls.Add(content);

            screens = new Panel[4];
            screens[0] = BuildHome();
            screens[1] = BuildDevices();
            screens[2] = BuildFiles();
            screens[3] = BuildSettings();
            for (int i = 0; i < screens.Length; i++)
            {
                screens[i].Location = new Point(0, 0);
                screens[i].Size = content.Size;
                screens[i].BackColor = Theme.Bg;
                screens[i].Visible = i == 0;
                content.Controls.Add(screens[i]);
            }
            navItems[0].Selected = true;

            toast = new RoundedPanel();
            toast.Radius = Theme.ButtonRadius;
            toast.Fill = Theme.Card;
            toast.SurfaceColor = Theme.Bg;
            toast.DrawBorder = false;
            toast.Size = new Size(420, 40);
            toast.Visible = false;
            Controls.Add(toast);
            toast.BringToFront();

            toastDot = new StatusDot();
            toastDot.SurfaceColor = toast.Fill;
            toastDot.DotColor = Theme.Accent;
            toastDot.Size = new Size(12, 12);
            toastDot.Location = new Point(16, 14);
            toast.Controls.Add(toastDot);

            toastLabel = Theme.MakeLabel("", Theme.Body, Theme.Ink, toast.Fill, 34, 0, 376, 40);
            toast.Controls.Add(toastLabel);

            BuildTray();
        }

        private void ShowScreen(int index)
        {
            if (index < 0 || index >= screens.Length) return;
            activeScreen = index;
            for (int i = 0; i < screens.Length; i++)
            {
                screens[i].Visible = i == index;
                navItems[i].Selected = i == index;
                navItems[i].Invalidate();
            }
            if (index == 2) localDrag = false;
        }

        private void OnFormClosing(object sender, FormClosingEventArgs e)
        {
            // X and Alt+F4 only hide. Without a tray icon closing must still
            // work, otherwise the window could never be closed. Windows
            // shutdown, Task Manager's "End task" and Application.Exit still
            // end the process.
            if (!exiting && trayIcon != null && e.CloseReason == CloseReason.UserClosing)
            {
                e.Cancel = true;
                HideToTray();
                return;
            }
            OnClosing();
        }

        private void OnClosing()
        {
            shuttingDown = true;
            if (pollTimer != null) pollTimer.Stop();
            if (animTimer != null) animTimer.Stop();
            StopDaemon();
            // Closing the job kills anything still assigned to it, including an
            // engine that ignored Kill().
            DisposeEngineJob();
            DisposeTray();
            Program.ReleaseSingleInstance();
        }

        /// <summary>
        /// Full teardown before a planned restart: timers, engine child, tray
        /// icon and the single-instance mutex. The replacement process must not
        /// lose the mutex race or inherit a headless tandem.exe.
        /// </summary>
        private void RestartApplication()
        {
            exiting = true;
            shuttingDown = true;
            if (pollTimer != null) pollTimer.Stop();
            if (animTimer != null) animTimer.Stop();
            StopDaemon();
            DisposeEngineJob();
            DisposeTray();
            Program.ReleaseSingleInstance();
            Application.Restart();
        }

        private void BuildTray()
        {
            trayHintShown = TrayPrefs.HintShown;
            trayMenu = new ContextMenuStrip();
            trayMenu.RenderMode = ToolStripRenderMode.System;
            trayMenu.Opening += delegate { BuildTrayMenu(); };

            trayIcon = new NotifyIcon();
            try
            {
                TrayIconFactory.Create(out trayNormalIcon, out trayErrorIcon);
            }
            catch (Exception error)
            {
                log.Append("tray: cannot build icons, using the generic app icon: " + Errors.Describe(error));
                trayNormalIcon = new Icon(SystemIcons.Application, 16, 16);
                trayErrorIcon = new Icon(SystemIcons.Application, 16, 16);
            }
            trayIcon.Icon = trayNormalIcon;
            trayIcon.Text = "Tandem — не подключено";
            trayIcon.ContextMenuStrip = trayMenu;
            trayIcon.DoubleClick += delegate { RestoreWindow(true); };
            trayIcon.MouseClick += delegate(object sender, MouseEventArgs e)
            {
                if (e.Button == MouseButtons.Left) RestoreWindow(true);
            };
            // Clicking the error balloon opens the app on the error.
            trayIcon.BalloonTipClicked += delegate { RestoreWindow(true); };
            trayIcon.Visible = true;
            UpdateTrayState();
        }

        private void DisposeTray()
        {
            if (trayIcon != null)
            {
                try { trayIcon.Visible = false; }
                catch (Exception error) { log.Append("tray: cannot hide the icon: " + Errors.Describe(error)); }
                try { trayIcon.Dispose(); }
                catch (Exception error) { log.Append("tray: cannot dispose the icon: " + Errors.Describe(error)); }
                trayIcon = null;
            }
            if (trayMenu != null)
            {
                try { trayMenu.Dispose(); }
                catch (Exception error) { log.Append("tray: cannot dispose the menu: " + Errors.Describe(error)); }
                trayMenu = null;
            }
            if (trayNormalIcon != null)
            {
                try { trayNormalIcon.Dispose(); }
                catch (Exception error) { log.Append("tray: cannot dispose the normal icon: " + Errors.Describe(error)); }
                trayNormalIcon = null;
            }
            if (trayErrorIcon != null)
            {
                try { trayErrorIcon.Dispose(); }
                catch (Exception error) { log.Append("tray: cannot dispose the error icon: " + Errors.Describe(error)); }
                trayErrorIcon = null;
            }
        }

        private void BuildTrayMenu()
        {
            if (trayMenu == null) return;
            // Clear() drops the references without disposing the native menu
            // items; reopening the menu for hours used to accumulate handles.
            while (trayMenu.Items.Count > 0)
            {
                ToolStripItem item = trayMenu.Items[0];
                trayMenu.Items.RemoveAt(0);
                item.Dispose();
            }

            ToolStripMenuItem open = new ToolStripMenuItem("Открыть Tandem");
            open.Click += delegate { RestoreWindow(true); };
            trayMenu.Items.Add(open);

            if (Visible)
            {
                ToolStripMenuItem hide = new ToolStripMenuItem("Свернуть");
                hide.Click += delegate { HideToTray(); };
                trayMenu.Items.Add(hide);
            }

            trayMenu.Items.Add(new ToolStripSeparator());

            ToolStripMenuItem exit = new ToolStripMenuItem("Выход");
            exit.Click += delegate { RequestExit(); };
            trayMenu.Items.Add(exit);
        }

        private void HideToTray()
        {
            if (exiting || shuttingDown) return;
            // Without an icon there would be no way back to the window.
            if (trayIcon == null) return;
            if (!Visible && !ShowInTaskbar) return;
            // Hide first: changing ShowInTaskbar recreates the HWND, and doing
            // that while the window is visible is the flash this is meant to
            // avoid. The taskbar button disappears with Hide() itself.
            Hide();
            ShowInTaskbar = false;
            if (!trayHintShown)
            {
                trayHintShown = true;
                TrayPrefs.MarkHintShown();
                ShowTrayBalloon("Tandem", "Tandem работает в трее. Выход — в меню иконки.", ToolTipIcon.Info);
            }
            UpdateTrayState();
        }

        private void RestoreWindow(bool fromTrayClick)
        {
            if (IsDisposed || exiting || shuttingDown) return;
            ShowInTaskbar = true;
            // Restore the state before showing: Show() on a minimized window
            // first creates a minimized taskbar button and only then animates.
            WindowState = FormWindowState.Normal;
            if (!Visible) Show();
            Activate();
            Native.ForceForeground(Handle);
            // A hidden engine error is opened on Home; a normal restore keeps
            // the page the user left (code expansion, pending, selected row).
            if (fromTrayClick && trayError.Length > 0) ShowScreen(0);
            UpdateTrayState();
        }

        /// <summary>Called by the second-launch listener in Program.</summary>
        internal void RestoreFromSecondLaunch()
        {
            // Only a flag: the listener must not touch Handle (it may be
            // recreated by ShowInTaskbar or still be missing) and the poll timer
            // on the UI thread performs the restore safely.
            showRequested = true;
        }

        private void UpdateTrayState()
        {
            if (trayIcon == null) return;
            string tooltip = BuildTrayTooltip();
            if (tooltip.Length > 63) tooltip = tooltip.Substring(0, 63);
            try { trayIcon.Text = tooltip; }
            catch (Exception error) { log.Append("tray: cannot set the tooltip: " + Errors.Describe(error)); }
            try { trayIcon.Icon = trayError.Length > 0 ? trayErrorIcon : trayNormalIcon; }
            catch (Exception error) { log.Append("tray: cannot set the icon: " + Errors.Describe(error)); }

            if (trayError.Length > 0 && trayError != lastTrayError && !Visible)
            {
                ShowTrayBalloon("Tandem", "Ошибка: " + trayError, ToolTipIcon.Error);
            }
            lastTrayError = trayError;
        }

        private string BuildTrayTooltip()
        {
            if (trayError.Length > 0) return "Tandem — ошибка подключения";
            if (state != null && state.Connected && state.Peer != null)
            {
                string name = state.Peer.Name;
                if (string.IsNullOrEmpty(name)) return "Tandem — подключено";
                const string prefix = "Tandem — подключено к ";
                int room = 63 - prefix.Length;
                if (name.Length > room && room > 1) name = name.Substring(0, room - 1) + "…";
                return prefix + name;
            }
            if (engineOnline) return "Tandem — ожидание подключения";
            return "Tandem — не подключено";
        }

        private void ShowTrayBalloon(string title, string text, ToolTipIcon icon)
        {
            if (trayIcon == null) return;
            if (text == null) text = "";
            if (text.Length > 240) text = text.Substring(0, 239) + "…";
            try { trayIcon.ShowBalloonTip(5000, title, text, icon); }
            catch (Exception error) { log.Append("tray: cannot show a balloon: " + Errors.Describe(error)); }
        }

        private void RequestExit()
        {
            string warning = BuildExitWarning();
            if (warning.Length > 0)
            {
                if (!ConfirmDialog.Ask(this, "Выйти из Tandem?", warning, "Выйти")) return;
            }
            ExitApplication();
        }

        private string BuildExitWarning()
        {
            List<string> parts = new List<string>();
            bool adopted = !demo && engineAdopted && daemon == null;
            if (state != null && state.Connected && state.Peer != null)
            {
                string name = state.Peer.Name;
                if (string.IsNullOrEmpty(name)) name = "второй компьютер";
                parts.Add(adopted
                    ? "Сейчас идёт сеанс с " + name +
                      ". Выход закроет только окно Tandem: движок запущен отдельно и продолжит работать, соединение сохранится."
                    : "Сейчас идёт сеанс с " + name +
                      ". Выход остановит движок и разорвёт соединение — управление останется на этом компьютере.");
            }
            if (state != null)
            {
                foreach (TransferRecord transfer in state.Transfers)
                {
                    if (transfer.Status != "active") continue;
                    string file = string.IsNullOrEmpty(transfer.Detail) ? Fmt.FileCount(transfer.Files) : transfer.Detail;
                    if (adopted)
                    {
                        parts.Add("Передача «" + file + "» продолжится: движок работает отдельно от окна.");
                    }
                    else
                    {
                        parts.Add("Передача «" + file + "» не завершена (" + Fmt.Percent(transfer) +
                            " %). Выход прервёт её: получатель получит неполный файл.");
                    }
                    break;
                }
            }
            if (parts.Count == 0) return "";
            StringBuilder text = new StringBuilder();
            for (int i = 0; i < parts.Count; i++)
            {
                if (i > 0) text.Append(Environment.NewLine).Append(Environment.NewLine);
                text.Append(parts[i]);
            }
            return text.ToString();
        }

        private void ExitApplication()
        {
            exiting = true;
            shuttingDown = true;
            DisposeTray();
            Close();
        }

        // ------------------------------------------------------------------
        // Screens: home
        // ------------------------------------------------------------------

        private Panel BuildHome()
        {
            home = new Panel();
            home.AutoScroll = true;
            home.BackColor = Theme.Bg;

            Label title = Theme.MakeLabel("Главная", Theme.H1, Theme.Ink, Theme.Bg, CardX, 14, 500, 32);
            home.Controls.Add(title);
            Label subtitle = Theme.MakeLabel("Состояние подключения и общий рабочий стол", Theme.Small, Theme.Muted, Theme.Bg, CardX, 50, 540, 18);
            home.Controls.Add(subtitle);

            // The only dark block in the app: the connection status panel.
            statusCard = new RoundedPanel();
            statusCard.Radius = Theme.HeroRadius;
            statusCard.Fill = Theme.Hero;
            statusCard.SurfaceColor = Theme.Bg;
            statusCard.DrawBorder = false;
            statusCard.Location = new Point(CardX, 84);
            statusCard.Size = new Size(CardW, 208);
            home.Controls.Add(statusCard);

            statusCard.Controls.Add(Theme.MakeLabel("Этот компьютер", Theme.SmallBold, Theme.HeroMuted, Theme.Hero, 22, 22, 380, 18));
            homeDevice = Theme.MakeLabel("", Theme.H3, Theme.HeroText, Theme.Hero, 22, 42, 420, 20);
            statusCard.Controls.Add(homeDevice);

            homeDot = new StatusDot();
            homeDot.SurfaceColor = Theme.Hero;
            homeDot.DotColor = Theme.HeroMuted;
            homeDot.Size = new Size(10, 10);
            homeDot.Location = new Point(24, 84);
            statusCard.Controls.Add(homeDot);

            homeStatus = Theme.MakeLabel("Запускаю движок…", Theme.Status, Theme.HeroText, Theme.Hero, 44, 64, 500, 52);
            // Transparent so the label never paints an opaque rectangle over
            // the rounded hero card: at 125 % it looked like a plaque on top of
            // the status word.
            homeStatus.BackColor = Color.Transparent;
            statusCard.Controls.Add(homeStatus);

            homePeer = Theme.MakeLabel("Это займёт пару секунд", Theme.Body, Theme.HeroMuted, Theme.Hero, 44, 118, 520, 20);
            homePeer.BackColor = Color.Transparent;
            homePeer.AutoEllipsis = true;
            statusCard.Controls.Add(homePeer);

            DividerLine heroLine = new DividerLine();
            heroLine.Surface = Theme.Hero;
            heroLine.LineColor = Theme.HeroLine;
            heroLine.Location = new Point(24, 152);
            heroLine.Size = new Size(CardW - 48, 1);
            statusCard.Controls.Add(heroLine);

            homeMetaLeft = Theme.MakeLabel("", Theme.Meta, Theme.HeroMuted, Theme.Hero, 24, 164, 380, 18);
            statusCard.Controls.Add(homeMetaLeft);
            homeMetaRight = Theme.MakeLabel("", Theme.Meta, Theme.HeroMuted, Theme.Hero, CardW - 24 - 280, 164, 280, 18);
            homeMetaRight.TextAlign = ContentAlignment.MiddleRight;
            statusCard.Controls.Add(homeMetaRight);

            homeAction = new RoundedButton();
            homeAction.Kind = ButtonKind.OnInk;
            homeAction.Text = "Показать код";
            homeAction.Font = Theme.SmallBold;
            homeAction.Size = new Size(132, 40);
            homeAction.Location = new Point(556, 22);
            homeAction.SurfaceColor = Theme.Hero;
            homeAction.Click += delegate { OnHomeAction(); };
            statusCard.Controls.Add(homeAction);

            // Pending approval row: a normal card, warn-dim icon, one primary.
            pendingCard = new RoundedPanel();
            pendingCard.Radius = Theme.CardRadius;
            pendingCard.Fill = Theme.Card;
            pendingCard.SurfaceColor = Theme.Bg;
            pendingCard.DrawBorder = false;
            pendingCard.Size = new Size(CardW, 76);
            pendingCard.Visible = false;
            home.Controls.Add(pendingCard);

            IconBadge pendingIcon = new IconBadge();
            pendingIcon.Icon = Glyph.Shield;
            pendingIcon.SurfaceColor = Theme.Card;
            pendingIcon.FillColor = Theme.WarnDim;
            pendingIcon.IconColor = Theme.Warn;
            pendingIcon.Size = new Size(36, 36);
            pendingIcon.Location = new Point(20, 20);
            pendingCard.Controls.Add(pendingIcon);

            pendingTitle = Theme.MakeLabel("Компьютер хочет подключиться", Theme.H3, Theme.Ink, Theme.Card, 68, 12, 360, 18);
            pendingTitle.AutoEllipsis = true;
            pendingCard.Controls.Add(pendingTitle);
            pendingSub = Theme.MakeLabel("", Theme.Meta, Theme.Muted, Theme.Card, 68, 30, 380, 16);
            pendingSub.AutoEllipsis = true;
            pendingCard.Controls.Add(pendingSub);
            pendingFingerprint = Theme.MakeLabel("", Theme.Mono, Theme.Muted, Theme.Card, 68, 54, 620, 18);
            pendingFingerprint.AutoEllipsis = false;
            pendingCard.Controls.Add(pendingFingerprint);

            pendingDeny = new RoundedButton();
            pendingDeny.Kind = ButtonKind.Ghost;
            pendingDeny.Text = "Отклонить";
            pendingDeny.Size = new Size(100, 36);
            pendingDeny.Location = new Point(592, 18);
            pendingDeny.SurfaceColor = Theme.Card;
            pendingDeny.Click += delegate { OnDenyPending(); };
            pendingCard.Controls.Add(pendingDeny);

            pendingApprove = new RoundedButton();
            pendingApprove.Kind = ButtonKind.Primary;
            pendingApprove.Text = "Подтвердить";
            pendingApprove.Size = new Size(132, 36);
            pendingApprove.Location = new Point(452, 18);
            pendingApprove.SurfaceColor = Theme.Card;
            pendingApprove.Click += delegate { OnApprovePending(); };
            pendingCard.Controls.Add(pendingApprove);
            pendingApprove.BringToFront();
            pendingDeny.BringToFront();

            // One grouped details card: screen row, metrics row, code row.
            codeCard = new RoundedPanel();
            codeCard.Radius = Theme.CardRadius;
            codeCard.Fill = Theme.Card;
            codeCard.SurfaceColor = Theme.Bg;
            codeCard.DrawBorder = false;
            codeCard.Size = new Size(CardW, 198);
            home.Controls.Add(codeCard);

            // Screen row.
            codeCard.Controls.Add(Theme.MakeLabel("Второй экран", Theme.H3, Theme.Ink, Theme.Card, 24, 10, 260, 18));
            homeLayoutHint = Theme.MakeLabel("Где находится второй компьютер", Theme.Small, Theme.Muted, Theme.Card, 24, 30, 300, 16);
            codeCard.Controls.Add(homeLayoutHint);

            Segmented segmented = new Segmented();
            segmented.Items = new string[] { "Слева", "Справа", "Сверху", "Снизу" };
            segmented.SurfaceColor = Theme.Card;
            segmented.Size = new Size(320, 34);
            segmented.Location = new Point(CardW - 24 - 320, 13);
            segmented.SelectedIndex = 1;
            segmented.SelectionChanged += delegate(object sender, EventArgs args)
            {
                Segmented source = (Segmented)sender;
                string side = SideOfIndex(source.SelectedIndex);
                OnLayoutChosen(side);
            };
            codeCard.Controls.Add(segmented);
            layoutSegments.Add(segmented);
            homeLayout = segmented;

            // Metrics row, no cards and no icons.
            statRtt = new Metric();
            statRtt.SurfaceColor = Theme.Card;
            statRtt.Location = new Point(24, 60);
            statRtt.Size = new Size(208, 72);
            statRtt.Value = "—";
            statRtt.Caption = "RTT до второго ПК";
            codeCard.Controls.Add(statRtt);

            statClipboard = new Metric();
            statClipboard.SurfaceColor = Theme.Card;
            statClipboard.Location = new Point(250, 60);
            statClipboard.Size = new Size(208, 72);
            statClipboard.Value = "0";
            statClipboard.Caption = "Событий за сеанс";
            codeCard.Controls.Add(statClipboard);

            statTransfers = new Metric();
            statTransfers.SurfaceColor = Theme.Card;
            statTransfers.Location = new Point(476, 60);
            statTransfers.Size = new Size(208, 72);
            statTransfers.Value = "0";
            statTransfers.Caption = "Нет активных передач";
            codeCard.Controls.Add(statTransfers);

            codeCard.Controls.Add(Theme.Divider(Theme.Card, 20, 60, CardW - 40));
            codeCard.Controls.Add(Theme.Divider(Theme.Card, 20, 133, CardW - 40));

            // Code row.
            codeCaption = Theme.MakeLabel("Код сопряжения", Theme.H3, Theme.Ink, Theme.Card, 24, 142, 300, 18);
            codeCard.Controls.Add(codeCaption);
            codeSub = Theme.MakeLabel("Резервный способ подключения", Theme.Small, Theme.Muted, Theme.Card, 24, 162, 340, 16);
            codeCard.Controls.Add(codeSub);

            codeMore = new RoundedButton();
            codeMore.Kind = ButtonKind.Ghost;
            codeMore.Text = "Дополнительно";
            codeMore.Font = Theme.SmallBold;
            int moreTextWidth = TextRenderer.MeasureText("Дополнительно", Theme.SmallBold,
                new Size(400, 20), TextFormatFlags.NoPadding | TextFormatFlags.SingleLine | TextFormatFlags.NoPrefix).Width;
            codeMore.Size = new Size(moreTextWidth + 48, 36);
            codeMore.Location = new Point(CardW - 24 - codeMore.Width, 146);
            codeMore.SurfaceColor = Theme.Card;
            codeMore.Click += delegate { SetMoreOpen(!moreOpen); };
            codeMore.Icon = Glyph.ChevronRight;
            codeCard.Controls.Add(codeMore);

            codeButton = new RoundedButton();
            codeButton.Kind = ButtonKind.Secondary;
            codeButton.Text = "Показать код";
            codeButton.Font = Theme.SmallBold;
            codeButton.Size = new Size(140, 36);
            codeButton.Location = new Point(codeMore.Left - 8 - codeButton.Width, 146);
            codeButton.SurfaceColor = Theme.Card;
            codeButton.Click += delegate { OnCodeButton(); };
            codeCard.Controls.Add(codeButton);

            moreDivider = Theme.Divider(Theme.Card, 20, 190, CardW - 40);
            moreDivider.Visible = false;
            codeCard.Controls.Add(moreDivider);

            if (role != "primary")
            {
                codeButton.Visible = false;
                codeMore.Left = CardW - 24 - 132;
            }

            BuildPrimaryMore();
            BuildSecondaryMore();

            RelayoutHome();
            return home;
        }

        private void BuildPrimaryMore()
        {
            Label hint = Theme.MakeLabel("Передайте адрес и код второму компьютеру", Theme.Meta, Theme.Muted, Theme.Card, 24, 252, 500, 16);
            codeCard.Controls.Add(hint);
            primaryMore.Add(hint);

            primaryCodeLabel = Theme.MakeLabel("", Theme.MonoCode, Theme.Accent, Theme.Card, 24, 204, 300, 28);
            codeCard.Controls.Add(primaryCodeLabel);
            primaryMore.Add(primaryCodeLabel);

            RoundedButton copy = new RoundedButton();
            copy.Kind = ButtonKind.Ghost;
            copy.Text = "Скопировать";
            copy.Font = Theme.SmallBold;
            copy.Size = new Size(132, 36);
            copy.Location = new Point(422, 204);
            copy.SurfaceColor = Theme.Card;
            copy.Click += delegate { CopyCode(); };
            codeCard.Controls.Add(copy);
            primaryMore.Add(copy);

            RoundedButton fresh = new RoundedButton();
            fresh.Kind = ButtonKind.Secondary;
            fresh.Text = "Новый код";
            fresh.Font = Theme.SmallBold;
            fresh.Size = new Size(126, 36);
            fresh.Location = new Point(562, 204);
            fresh.SurfaceColor = Theme.Card;
            fresh.Click += delegate { RequestNewCode(); };
            codeCard.Controls.Add(fresh);
            primaryMore.Add(fresh);
        }

        private void BuildSecondaryMore()
        {
            Field host = new Field();
            host.SurfaceColor = Theme.Card;
            host.Size = new Size(240, 40);
            host.Location = new Point(24, 204);
            host.Placeholder = "192.168.1.10:24800";
            manualHost = host.Box;
            manualHost.KeyDown += OnManualKeyDown;
            codeCard.Controls.Add(host);
            secondaryMore.Add(host);

            Field codeField = new Field();
            codeField.SurfaceColor = Theme.Card;
            codeField.Size = new Size(180, 40);
            codeField.Location = new Point(276, 204);
            codeField.Placeholder = "K7QM-3XP9";
            codeField.Box.CharacterCasing = CharacterCasing.Upper;
            manualCode = codeField.Box;
            manualCode.KeyDown += OnManualKeyDown;
            codeCard.Controls.Add(codeField);
            secondaryMore.Add(codeField);

            RoundedButton connect = new RoundedButton();
            connect.Kind = ButtonKind.Secondary;
            connect.Text = "Подключиться";
            connect.Font = Theme.SmallBold;
            connect.Size = new Size(152, 40);
            connect.Location = new Point(CardW - 24 - 152, 204);
            connect.SurfaceColor = Theme.Card;
            connect.Click += delegate { ManualConnect(); };
            codeCard.Controls.Add(connect);
            secondaryMore.Add(connect);

            manualStatus = Theme.MakeLabel("Введите адрес главного ПК. Код нужен только для первого сопряжения.",
                Theme.Meta, Theme.Muted, Theme.Card, 24, 252, 600, 16);
            codeCard.Controls.Add(manualStatus);
            secondaryMore.Add(manualStatus);

            SetMoreControlsVisible(secondaryMore, false);
            SetMoreControlsVisible(primaryMore, false);
        }

        /// <summary>Small state line under the manual address fields.</summary>
        private void SetManualStatus(string text, bool error)
        {
            if (manualStatus == null) return;
            manualStatus.Text = text == null ? "" : text;
            manualStatus.ForeColor = error ? Theme.Danger : Theme.Muted;
        }

        private void SetMoreControlsVisible(List<Control> controls, bool visible)
        {
            foreach (Control control in controls) control.Visible = visible;
        }

        private void RelayoutHome()
        {
            int y = S(84);
            statusCard.Location = new Point(S(CardX), y);
            y = statusCard.Bottom + S(12);

            bool pending = state.Pending != null;
            pendingCard.Visible = pending;
            if (pending)
            {
                pendingCard.Location = new Point(S(CardX), y);
                y = pendingCard.Bottom + S(12);
            }

            codeCard.Location = new Point(S(CardX), y);
            codeCard.Height = moreOpen ? S(286) : S(198);
            // DESIGN.md suggests hiding the metrics row while a pending card is
            // shown. At 980x760 the full 198px details card still ends at 590px
            // (pending + metrics + code), so we keep the live metrics instead of
            // leaving an empty band. Pending and its buttons never overlap the
            // details card: its y is derived from pending.Bottom + 12 above.

            if (pending)
            {
                pendingCard.BringToFront();
                pendingApprove.BringToFront();
                pendingDeny.BringToFront();
            }
        }

        private void SetMoreOpen(bool open)
        {
            moreOpen = open;
            if (open && role == "primary" && codeVisible) SetCodeVisible(false);
            if (moreDivider != null) moreDivider.Visible = open;
            bool isPrimary = role == "primary";
            SetMoreControlsVisible(primaryMore, open && isPrimary);
            SetMoreControlsVisible(secondaryMore, open && !isPrimary);
            if (primaryCodeLabel != null) primaryCodeLabel.Text = code;
            codeMore.Icon = open ? Glyph.ChevronDown : Glyph.ChevronRight;
            codeMore.Text = open ? "Свернуть" : "Дополнительно";
            codeMore.Left = codeCard.Width - S(24) - codeMore.Width;
            RelayoutHome();
        }

        private void OnHomeAction()
        {
            if (engineFatal)
            {
                RestartEngine();
                return;
            }
            if (engineStoppedByUser)
            {
                RestartEngine();
                return;
            }
            if (state.Connected)
            {
                RunCommand("disconnect", null, delegate(ControlReply reply)
                {
                    if (reply.Ok)
                    {
                        state.Peer = null;
                        state.Captured = false;
                        state.Status = "не подключено";
                        state.StartedAtMs = 0;
                        state.RttMs = null;
                        state.LastError = null;
                        ShowToast("Сеанс завершён", Theme.Muted);
                        ApplyState(state);
                    }
                    else if (IsNoPeerError(reply.Error))
                    {
                        // Already idle: this is not a red error. Reconcile with
                        // the daemon; the clean end already reset its status.
                        RequestStatus();
                    }
                    else
                    {
                        ShowToast(Fmt.Error(reply.Error), Theme.Danger);
                    }
                });
                return;
            }
            if (awaiting)
            {
                ShowToast("Ожидаем подтверждения на " + awaitingName, Theme.Muted);
                return;
            }
            if (role == "secondary")
            {
                PeerRecord target = BestConnectTarget();
                if (target == null)
                {
                    ShowScreen(1);
                    ShowToast("Выберите компьютер для подключения", Theme.Muted);
                    return;
                }
                ConnectDevice(target);
                return;
            }
            // Primary: make the fallback code visible and generate one if needed.
            SetMoreOpen(true);
            if (string.IsNullOrEmpty(code))
            {
                RequestNewCode();
            }
            else
            {
                SetCodeVisible(true);
            }
        }

        /// <summary>
        /// Sets the single hero action. The width follows the label so the
        /// button never clips ("Перезапустить движок" is longer than the
        /// original 132 px canvas).
        /// </summary>
        private void SetHomeAction(string text, ButtonKind kind, bool enabled)
        {
            if (homeAction == null) return;
            homeAction.Icon = Glyph.None;
            homeAction.Text = text;
            homeAction.Kind = kind;
            homeAction.Enabled = enabled;
            int width = TextRenderer.MeasureText(text, Theme.SmallBold, new Size(400, 20),
                TextFormatFlags.NoPadding | TextFormatFlags.SingleLine | TextFormatFlags.NoPrefix).Width + S(44);
            if (width < S(132)) width = S(132);
            if (width > S(240)) width = S(240);
            homeAction.Size = new Size(width, S(40));
            homeAction.Left = S(CardW - 24) - width;
        }

        private PeerRecord BestConnectTarget()
        {
            foreach (PeerRecord peer in state.Trusted)
            {
                if (peer.Connected) return peer;
            }
            if (state.Trusted.Count > 0) return state.Trusted[0];
            foreach (PeerRecord peer in state.Discovered)
            {
                if (peer.Trusted) return peer;
            }
            // A discovered, not-yet-trusted PC is still a valid target: the daemon
            // asks the primary for approval after connect.
            foreach (PeerRecord peer in state.Discovered)
            {
                return peer;
            }
            return null;
        }

        private void OnApprovePending()
        {
            if (state.Pending == null) return;
            PendingRecord pending = state.Pending;
            Dictionary<string, object> args = new Dictionary<string, object>();
            args["device_id"] = pending.DeviceId;
            pendingApprove.Enabled = false;
            pendingDeny.Enabled = false;
            RunCommand("approve", args, delegate(ControlReply reply)
            {
                if (reply.Ok)
                {
                    ShowToast("Компьютер " + pending.Name + " подтверждён", Theme.Accent);
                    state.Pending = null;
                }
                else
                {
                    ShowToast(Fmt.Error(reply.Error), Theme.Danger);
                }
                pendingApprove.Enabled = true;
                pendingDeny.Enabled = true;
                ApplyState(state);
            });
        }

        private void OnDenyPending()
        {
            if (state.Pending == null) return;
            PendingRecord pending = state.Pending;
            Dictionary<string, object> args = new Dictionary<string, object>();
            args["device_id"] = pending.DeviceId;
            RunCommand("deny", args, delegate(ControlReply reply)
            {
                if (reply.Ok)
                {
                    ShowToast("Запрос отклонён", Theme.Muted);
                    state.Pending = null;
                }
                else
                {
                    ShowToast(Fmt.Error(reply.Error), Theme.Danger);
                }
                ApplyState(state);
            });
        }

        private void OnLayoutChosen(string side)
        {
            if (role != "primary")
            {
                // The primary owns the screen side. Disabled segments must not
                // send layout or claim success on the secondary.
                ApplyLayoutSelection(SideIndex(state.LayoutSide));
                return;
            }
            ApplyLayoutSelection(SideIndex(side));
            Dictionary<string, object> args = new Dictionary<string, object>();
            args["side"] = side;
            string label = SideLabel(side);
            RunCommand("layout", args, delegate(ControlReply reply)
            {
                if (reply.Ok)
                {
                    state.LayoutSide = side;
                    ShowToast("Второй экран: " + label, Theme.Accent);
                }
                else
                {
                    ShowToast(Fmt.Error(reply.Error), Theme.Danger);
                    ApplyLayoutSelection(SideIndex(state.LayoutSide));
                }
            });
        }

        private void ApplyLayoutSelection(int index)
        {
            foreach (Segmented segment in layoutSegments)
            {
                segment.SetSelected(index, false);
            }
        }

        private void OnCodeButton()
        {
            if (role != "primary")
            {
                SetMoreOpen(!moreOpen);
                if (moreOpen && manualHost != null) manualHost.Focus();
                return;
            }
            if (codeVisible)
            {
                SetCodeVisible(false);
                return;
            }
            if (moreOpen) SetMoreOpen(false);
            if (!string.IsNullOrEmpty(code))
            {
                SetCodeVisible(true);
                return;
            }
            RequestNewCode();
        }

        private void SetCodeVisible(bool visible)
        {
            codeVisible = visible;
            codeButton.Text = visible ? "Скрыть код" : "Показать код";
            if (visible)
            {
                codeSub.Font = Theme.MonoCode;
                codeSub.ForeColor = Theme.Accent;
                codeSub.Top = S(162);
                codeSub.Height = S(20);
                codeSub.Text = code;
                codeCaption.Text = "Код сопряжения";
            }
            else
            {
                codeSub.Font = Theme.Small;
                codeSub.ForeColor = Theme.Muted;
                codeSub.Top = S(162);
                codeSub.Height = S(16);
                codeSub.Text = role == "primary" ? "Резервный способ подключения" : "Ручное подключение по адресу";
            }
        }

        private void RequestNewCode()
        {
            RunCommand("code", null, delegate(ControlReply reply)
            {
                if (!reply.Ok)
                {
                    ShowToast(Fmt.Error(reply.Error), Theme.Danger);
                    return;
                }
                object value;
                if (reply.Data != null && reply.Data.TryGetValue("code", out value) && value != null)
                {
                    code = value.ToString();
                    state.PairingCode = code;
                    object seconds;
                    if (reply.Data.TryGetValue("expires_in", out seconds))
                    {
                        codeSeconds = (int)Js.LongOf(seconds);
                        state.PairingSecondsLeft = codeSeconds;
                    }
                    if (primaryCodeLabel != null) primaryCodeLabel.Text = code;
                    if (moreOpen) SetCodeVisible(false);
                    else SetCodeVisible(true);
                    ShowToast("Новый код создан", Theme.Accent);
                }
            });
        }

        private void CopyCode()
        {
            string value = !string.IsNullOrEmpty(code) ? code : state.PairingCode;
            if (string.IsNullOrEmpty(value))
            {
                ShowToast("Код ещё не создан", Theme.Muted);
                return;
            }
            try
            {
                Clipboard.SetText(value);
                ShowToast("Код скопирован", Theme.Accent);
            }
            catch (Exception error)
            {
                log.Append("code: cannot copy to the clipboard: " + Errors.Describe(error));
                ShowToast("Не удалось скопировать код", Theme.Danger);
            }
        }

        private void OnManualKeyDown(object sender, KeyEventArgs e)
        {
            if (e.KeyCode != Keys.Enter) return;
            e.SuppressKeyPress = true;
            ManualConnect();
        }

        private void ManualConnect()
        {
            string rawHost = manualHost == null ? "" : manualHost.Text.Trim();
            string pairCode = manualCode == null ? "" : manualCode.Text.Trim();

            // Enter is a full action: a second press while a probe or an approval
            // wait is in flight must not queue another one behind it.
            if (awaiting)
            {
                ShowToast("Уже ждём подтверждения на " +
                    (string.IsNullOrEmpty(awaitingName) ? "втором компьютере" : awaitingName), Theme.Muted);
                return;
            }
            if (commandBusy)
            {
                ShowToast("Дождитесь завершения предыдущего действия", Theme.Muted);
                return;
            }

            if (rawHost.Length == 0)
            {
                SetManualStatus("Введите адрес главного компьютера", true);
                ShowToast("Введите адрес главного компьютера", Theme.Danger);
                return;
            }
            string hostValue;
            int portValue;
            if (!SplitHostPort(rawHost, out hostValue, out portValue))
            {
                SetManualStatus("Проверьте адрес: укажите IP или имя и, при необходимости, порт", true);
                ShowToast("Проверьте адрес: укажите IP или имя и, при необходимости, порт", Theme.Danger);
                return;
            }
            if (!ValidateHost(hostValue))
            {
                SetManualStatus("Проверьте адрес: только буквы, цифры, точки и дефис", true);
                ShowToast("Проверьте адрес: только буквы, цифры, точки и дефис", Theme.Danger);
                return;
            }
            if (pairCode.Length > 0 && !ValidateCode(pairCode))
            {
                SetManualStatus("Код содержит недопустимые символы", true);
                ShowToast("Код содержит недопустимые символы", Theme.Danger);
                return;
            }
            if (state.Connected)
            {
                SetManualStatus("Сначала отключите текущий компьютер", true);
                ShowToast("Сначала отключите текущий компьютер", Theme.Muted);
                return;
            }

            // Both paths probe first: the code (or the approval request) must
            // never leave for a certificate the user has not confirmed.
            SetManualStatus("Проверяю " + hostValue + ":" + portValue + "…", false);
            ShowToast("Проверяю сервер…", Theme.Muted);
            Dictionary<string, object> probeArgs = new Dictionary<string, object>();
            probeArgs["host"] = hostValue;
            probeArgs["port"] = portValue;
            RunCommand("probe", probeArgs, delegate(ControlReply reply)
            {
                if (!reply.Ok)
                {
                    string message = Fmt.Error(reply.Error);
                    SetManualStatus(message, true);
                    ShowToast(message, Theme.Danger);
                    return;
                }
                string fingerprint = Js.Str(reply.Data, "fingerprint");
                string name = Js.Str(reply.Data, "name");
                if (string.IsNullOrEmpty(name)) name = hostValue;
                if (string.IsNullOrEmpty(fingerprint))
                {
                    SetManualStatus("Сервер не вернул отпечаток. Подключение отменено.", true);
                    ShowToast("Сервер не вернул отпечаток. Подключение отменено.", Theme.Danger);
                    return;
                }
                SetManualStatus("Отпечаток: " + ShortFingerprint(fingerprint), false);

                string question = "Сервер: " + name + "\n\nОтпечаток:\n" + fingerprint + "\n\n" +
                    (pairCode.Length > 0
                        ? "Совпадает с отпечатком на главном ПК? Код будет отправлен только этому серверу."
                        : "Совпадает с отпечатком на главном ПК? Запрос на подключение появится на главном ПК.");
                if (!ConfirmDialog.Ask(this, "Подтвердить компьютер", question,
                        pairCode.Length > 0 ? "Подключиться" : "Запросить доступ", ButtonKind.Primary))
                {
                    SetManualStatus("Подключение отменено", false);
                    return;
                }

                Dictionary<string, object> args = new Dictionary<string, object>();
                args["host"] = hostValue;
                args["port"] = portValue;
                args["fingerprint"] = fingerprint;
                if (pairCode.Length > 0) args["code"] = pairCode;

                awaiting = true;
                awaitingName = name;
                awaitingSince = DateTime.UtcNow;
                awaitingStartError = state == null || state.LastError == null ? "" : state.LastError;
                string pendingText = pairCode.Length > 0
                    ? "Сопрягаюсь с " + name + "…"
                    : "Ждём подтверждения на " + name;
                SetManualStatus(pendingText, false);
                ShowToast(pendingText, Theme.Muted);
                RunCommand("connect", args, delegate(ControlReply connectReply)
                {
                    if (!connectReply.Ok)
                    {
                        awaiting = false;
                        awaitingName = null;
                        string message = Fmt.Error(connectReply.Error);
                        SetManualStatus(message, true);
                        ShowToast(message, Theme.Danger);
                    }
                    else
                    {
                        bool queued = Js.Bool(connectReply.Data, "queued");
                        SetManualStatus("Ждём подтверждения на " + name, false);
                        ShowToast(queued
                            ? "Ждём подтверждения на " + name
                            : "Подключаюсь к " + name + "…", Theme.Muted);
                    }
                    ApplyState(state);
                });
            });
        }

        /// <summary>First and last certificate hash characters, for the inline state line.</summary>
        private static string ShortFingerprint(string fingerprint)
        {
            if (string.IsNullOrEmpty(fingerprint)) return "";
            string value = fingerprint.Trim();
            int colon = value.LastIndexOf(':');
            if (colon >= 0 && colon < value.Length - 1) value = value.Substring(colon + 1);
            if (value.Length > 20) return value.Substring(0, 8) + "…" + value.Substring(value.Length - 8);
            return value;
        }

        private static bool SplitHostPort(string value, out string host, out int port)
        {
            host = value == null ? "" : value.Trim();
            port = 24800;
            if (host.Length == 0) return false;
            int colon = host.LastIndexOf(':');
            if (colon > 0 && colon < host.Length - 1)
            {
                int parsed;
                if (int.TryParse(host.Substring(colon + 1), out parsed) && parsed > 0 && parsed <= 65535)
                {
                    host = host.Substring(0, colon);
                    port = parsed;
                    return true;
                }
            }
            return host.IndexOf(':') < 0;
        }

        // ------------------------------------------------------------------
        // Screens: devices
        // ------------------------------------------------------------------

        private Panel BuildDevices()
        {
            Panel devices = new Panel();
            devices.BackColor = Theme.Bg;

            Label title = Theme.MakeLabel("Устройства", Theme.H1, Theme.Ink, Theme.Bg, CardX, 14, 500, 32);
            devices.Controls.Add(title);
            Label subtitle = Theme.MakeLabel("Компьютеры рядом и доверенные подключения", Theme.Small, Theme.Muted, Theme.Bg, CardX, 50, 540, 18);
            devices.Controls.Add(subtitle);

            refreshButton = new RoundedButton();
            refreshButton.Kind = ButtonKind.Ghost;
            refreshButton.Text = "Обновить";
            refreshButton.Icon = Glyph.Refresh;
            refreshButton.Size = new Size(132, 36);
            refreshButton.Location = new Point(CardX + CardW - 132, 20);
            refreshButton.SurfaceColor = Theme.Bg;
            refreshButton.Click += delegate { RefreshDiscovery(); };
            devices.Controls.Add(refreshButton);

            devicesBody = new Panel();
            devicesBody.Location = new Point(0, 84);
            devicesBody.Size = new Size(WindowWidth - NavWidth, WindowHeight - TitleHeight - 84);
            devicesBody.BackColor = Theme.Bg;
            devices.Controls.Add(devicesBody);
            return devices;
        }

        private void RefreshDiscovery()
        {
            ShowToast("Ищу компьютеры в сети…", Theme.Muted);
            RequestStatus();
        }

        private void RebuildDevices()
        {
            if (devicesBody == null) return;
            for (int i = devicesBody.Controls.Count - 1; i >= 0; i--)
            {
                Control control = devicesBody.Controls[i];
                devicesBody.Controls.RemoveAt(i);
                control.Dispose();
            }

            int y = 4;
            List<PeerRecord> nearby = new List<PeerRecord>();
            foreach (PeerRecord peer in state.Discovered)
            {
                if (!peer.Trusted) nearby.Add(peer);
            }
            int nearbyShown = Math.Min(3, nearby.Count);
            AddSectionCaption(devicesBody, "Рядом", nearbyShown, y);
            y += 24;

            if (nearby.Count == 0)
            {
                bool hasTrusted = state.Trusted.Count > 0;
                RoundedPanel empty = new RoundedPanel();
                empty.Radius = Theme.CardRadius;
                empty.Fill = Theme.Card;
                empty.SurfaceColor = Theme.Bg;
                empty.DrawBorder = false;
                empty.Size = new Size(CardW, 112);

                IconBadge badge = new IconBadge();
                badge.Icon = Glyph.Search;
                badge.SurfaceColor = Theme.Card;
                badge.FillColor = Theme.CardAlt;
                badge.IconColor = Theme.Muted;
                badge.Size = new Size(40, 40);
                badge.Location = new Point(CardW / 2 - 20, 18);
                empty.Controls.Add(badge);

                string titleText = hasTrusted ? "Новых компьютеров не найдено" : AnimationDots("Ищем компьютеры в сети");
                Label search = Theme.MakeLabel(titleText, Theme.BodyBold, Theme.Ink, Theme.Card, 32, 64, CardW - 64, 20);
                search.TextAlign = ContentAlignment.MiddleCenter;
                if (!hasTrusted) search.Name = "searchLabel";
                empty.Controls.Add(search);

                string hintText;
                if (hasTrusted) hintText = "Доверенные компьютеры перечислены ниже";
                else if (demo) hintText = "Демо-режим: список намеренно ограничен";
                else if (engineOnline) hintText = "Проверьте сеть, брандмауэр и одинаковую версию Tandem на обоих ПК";
                else if (engineFailure.Length > 0) hintText = engineFailure;
                else if (engineStoppedByUser) hintText = "Движок остановлен — запустите его в «Настройках»";
                else if (engineStopping) hintText = "Останавливаю движок…";
                else hintText = "Запускаю движок…";
                Label hint = Theme.MakeLabel(hintText, Theme.Small, Theme.Muted, Theme.Card, 32, 86, CardW - 64, 18);
                hint.TextAlign = ContentAlignment.MiddleCenter;
                hint.Name = "searchHint";
                empty.Controls.Add(hint);

                ScaleNew(empty);
                empty.Location = new Point(S(CardX), S(y));
                devicesBody.Controls.Add(empty);
                y += 112 + 16;
            }
            else
            {
                int shown = 0;
                foreach (PeerRecord peer in nearby)
                {
                    if (shown >= 3) break;
                    DeviceRow row = BuildDeviceRow(peer, y, false);
                    devicesBody.Controls.Add(row);
                    y += 68 + 8;
                    shown++;
                }
                if (nearby.Count > shown)
                {
                    Label more = Theme.MakeLabel("и ещё " + (nearby.Count - shown) + " в сети", Theme.Small, Theme.Muted, Theme.Bg, 0, 0, 300, 18);
                    ScaleNew(more);
                    more.Location = new Point(S(CardX) + S(8), S(y) - S(6));
                    devicesBody.Controls.Add(more);
                    y += 16;
                }
                y += 16;
            }

            int trustedShown = Math.Min(3, state.Trusted.Count);
            AddSectionCaption(devicesBody, "Доверенные", trustedShown, y);
            y += 24;

            if (state.Trusted.Count == 0)
            {
                RoundedPanel empty = new RoundedPanel();
                empty.Radius = Theme.CardRadius;
                empty.Fill = Theme.Card;
                empty.SurfaceColor = Theme.Bg;
                empty.DrawBorder = false;
                empty.Size = new Size(CardW, 72);

                IconBadge badge = new IconBadge();
                badge.Icon = Glyph.Shield;
                badge.SurfaceColor = Theme.Card;
                badge.FillColor = Theme.CardAlt;
                badge.IconColor = Theme.Muted;
                badge.Size = new Size(32, 32);
                badge.Location = new Point(20, 20);
                empty.Controls.Add(badge);

                Label text = Theme.MakeLabel("Доверенных компьютеров пока нет", Theme.BodyBold, Theme.Ink, Theme.Card, 64, 16, 420, 20);
                empty.Controls.Add(text);
                Label hint = Theme.MakeLabel("Подтвердите запрос в списке «Рядом» — компьютер появится здесь", Theme.Small, Theme.Muted, Theme.Card, 64, 38, 560, 18);
                empty.Controls.Add(hint);

                ScaleNew(empty);
                empty.Location = new Point(S(CardX), S(y));
                devicesBody.Controls.Add(empty);
                y += 72 + 16;
            }
            else
            {
                int shown = 0;
                foreach (PeerRecord peer in state.Trusted)
                {
                    if (shown >= 3) break;
                    DeviceRow row = BuildDeviceRow(peer, y, true);
                    devicesBody.Controls.Add(row);
                    y += 68 + 8;
                    shown++;
                }
                if (state.Trusted.Count > shown)
                {
                    Label more = Theme.MakeLabel("и ещё " + (state.Trusted.Count - shown) + " доверенных", Theme.Small, Theme.Muted, Theme.Bg, 0, 0, 300, 18);
                    ScaleNew(more);
                    more.Location = new Point(S(CardX) + S(8), S(y) - S(6));
                    devicesBody.Controls.Add(more);
                    y += 16;
                }
                y += 8;
            }

            // A quiet footer line instead of another card; it fills the bottom
            // without pretending to be an action.
            int footerY = devicesBody.Height - S(30);
            if (footerY > S(y) + S(8))
            {
                Label footer = Theme.MakeLabel("Компьютеры находятся автоматически, когда Tandem запущен на обоих ПК.",
                    Theme.Small, Theme.Faint, Theme.Bg, 0, 0, CardW, 18);
                ScaleNew(footer);
                footer.Location = new Point(S(CardX), footerY);
                footer.TextAlign = ContentAlignment.MiddleLeft;
                devicesBody.Controls.Add(footer);
            }
        }

        private bool IsConnectedTo(PeerRecord peer)
        {
            if (!state.Connected || state.Peer == null || peer == null) return false;
            return SameId(state.Peer.DeviceId, peer.DeviceId) ||
                   string.Equals(state.Peer.Name, peer.Name, StringComparison.OrdinalIgnoreCase);
        }

        private void AddSectionCaption(Control parent, string text, int count, int y)
        {
            Label caption = Theme.MakeLabel(text, Theme.H3, Theme.Ink, Theme.Bg, 0, 0, 260, 24);
            ScaleNew(caption);
            caption.Location = new Point(S(CardX), S(y));
            parent.Controls.Add(caption);

            Label countLabel = Theme.MakeLabel(HumanCount(count), Theme.Small, Theme.Muted, Theme.Bg, 0, 0, 220, 20);
            countLabel.TextAlign = ContentAlignment.MiddleRight;
            ScaleNew(countLabel);
            countLabel.Location = new Point(S(CardX + CardW - 220), S(y) + S(2));
            parent.Controls.Add(countLabel);
        }

        private DeviceRow BuildDeviceRow(PeerRecord peer, int y, bool trustedSection)
        {
            bool connected = state.Connected && state.Peer != null &&
                (SameId(state.Peer.DeviceId, peer.DeviceId) ||
                 string.Equals(state.Peer.Name, peer.Name, StringComparison.OrdinalIgnoreCase));
            bool pending = state.Pending != null && SameId(state.Pending.DeviceId, peer.DeviceId);
            bool trusted = peer.Trusted || trustedSection;

            DeviceRow row = new DeviceRow(uiScale);
            row.Location = new Point(S(CardX), S(y));

            string detail;
            if (trustedSection)
            {
                detail = string.IsNullOrEmpty(peer.Host) ? "" : peer.Host + (peer.Port > 0 ? ":" + peer.Port : "");
                if (connected) detail = string.IsNullOrEmpty(detail) ? "Подключено сейчас" : detail + " · подключено";
                else
                {
                    string seen = Fmt.LastSeen(peer.LastSeenMs);
                    if (seen.Length > 0) detail = (detail.Length > 0 ? detail + " · " : "") + seen;
                }
            }
            else
            {
                detail = string.IsNullOrEmpty(peer.Host) ? "" : peer.Host + (peer.Port > 0 ? ":" + peer.Port : "");
                if (peer.PairingOpen) detail += " · ждёт подтверждения";
                else if (!connected) detail += " · " + Fmt.LastSeen(peer.LastSeenMs);
            }

            if (trustedSection)
            {
                if (connected)
                {
                    row.Configure(peer.Name, detail, Glyph.Devices, "Подключено", RoleTone.Accent,
                        "Отключить", ButtonKind.Ghost);
                    row.Action.Click += delegate { OnDisconnectPeer(); };
                }
                else
                {
                    // The primary cannot dial a secondary: only the secondary
                    // initiates. Say that instead of showing a dead "Подключить".
                    if (role != "secondary")
                    {
                        detail = (detail.Length > 0 ? detail + " · " : "") + "ждёт подключения";
                    }
                    row.Configure(peer.Name, detail, Glyph.Devices, "Доверен", RoleTone.Neutral,
                        "Забыть", ButtonKind.Danger);
                    PeerRecord target = peer;
                    row.Action.Click += delegate { OnForget(target); };
                    if (role == "secondary")
                    {
                        row.ShowConnectAction(delegate { ConnectDevice(target); });
                    }
                }
                return row;
            }

            if (connected)
            {
                row.Configure(peer.Name, detail, Glyph.Devices, "Подключено", RoleTone.Accent,
                    "Отключить", ButtonKind.Ghost);
                row.Action.Click += delegate { OnDisconnectPeer(); };
            }
            else if (pending)
            {
                if (role == "primary")
                {
                    row.Configure(peer.Name, detail, Glyph.Shield, "Запрос", RoleTone.Warn, "Подтвердить", ButtonKind.Primary);
                    row.Action.Click += delegate { OnApprovePending(); };
                    row.ShowSecondaryAction("Отклонить", ButtonKind.Ghost, delegate { OnDenyPending(); });
                }
                else
                {
                    row.Configure(peer.Name, detail, Glyph.Devices, "Ожидаем", RoleTone.Warn, "Ожидаем", ButtonKind.Ghost);
                    row.Action.Enabled = false;
                }
            }
            else if (trusted)
            {
                if (role == "secondary")
                {
                    row.Configure(peer.Name, detail, Glyph.Devices, "Доверен", RoleTone.Accent, "Подключить", ButtonKind.Secondary);
                    PeerRecord target = peer;
                    row.Action.Click += delegate { ConnectDevice(target); };
                }
                else
                {
                    row.Configure(peer.Name, detail, Glyph.Devices, "Доверен", RoleTone.Accent, "", ButtonKind.Ghost);
                    row.HideActions();
                }
            }
            else
            {
                if (role == "primary")
                {
                    row.Configure(peer.Name, detail, Glyph.Devices, "Не сопряжён", RoleTone.Neutral, "", ButtonKind.Ghost);
                    row.HideActions();
                }
                else
                {
                    row.Configure(peer.Name, detail, Glyph.Devices, "Не сопряжён", RoleTone.Neutral, "Запросить доступ", ButtonKind.Secondary);
                    PeerRecord target = peer;
                    row.Action.Click += delegate { ConnectDevice(target); };
                }
            }
            return row;
        }

        private void OnDisconnectPeer()
        {
            RunCommand("disconnect", null, delegate(ControlReply reply)
            {
                if (reply.Ok)
                {
                    state.Peer = null;
                    state.Captured = false;
                    state.Status = "не подключено";
                    state.StartedAtMs = 0;
                    state.RttMs = null;
                    state.LastError = null;
                    ShowToast("Подключение закрыто", Theme.Muted);
                    ApplyState(state);
                }
                else if (IsNoPeerError(reply.Error))
                {
                    RequestStatus();
                }
                else
                {
                    ShowToast(Fmt.Error(reply.Error), Theme.Danger);
                }
            });
        }

        private void ConnectDevice(PeerRecord device)
        {
            if (device == null) return;
            awaiting = true;
            awaitingName = device.Name;
            awaitingSince = DateTime.UtcNow;
            awaitingStartError = state == null || state.LastError == null ? "" : state.LastError;
            ShowToast(role == "primary"
                ? "Приглашение отправлено на " + device.Name
                : "Ожидаем подтверждения на " + device.Name + "…", Theme.Muted);
            Dictionary<string, object> args = new Dictionary<string, object>();
            if (!string.IsNullOrEmpty(device.DeviceId)) args["device_id"] = device.DeviceId;
            if (!string.IsNullOrEmpty(device.Host)) args["host"] = device.Host;
            RunCommand("connect", args, delegate(ControlReply reply)
            {
                if (!reply.Ok)
                {
                    awaiting = false;
                    awaitingName = null;
                    ShowToast(Fmt.Error(reply.Error), Theme.Danger);
                    ApplyState(state);
                    return;
                }
                ShowToast(role == "primary"
                    ? "Ждём подтверждения на " + device.Name
                    : "Подключаюсь к " + device.Name + "…", Theme.Muted);
                RequestStatus();
            });
        }

        private void OnForget(PeerRecord peer)
        {
            if (peer == null) return;
            string question = "«" + peer.Name + "» больше не сможет подключаться без повторного сопряжения.";
            if (!ConfirmDialog.Ask(this, "Забыть " + peer.Name + "?", question, "Забыть")) return;

            Dictionary<string, object> args = new Dictionary<string, object>();
            args["device_id"] = peer.DeviceId;
            RunCommand("forget", args, delegate(ControlReply reply)
            {
                if (reply.Ok)
                {
                    ShowToast(peer.Name + " забыт", Theme.Muted);
                    state.Trusted.Remove(peer);
                    foreach (PeerRecord item in state.Discovered)
                    {
                        if (SameId(item.DeviceId, peer.DeviceId)) item.Trusted = false;
                    }
                    ApplyState(state);
                }
                else
                {
                    ShowToast(Fmt.Error(reply.Error), Theme.Danger);
                }
            });
        }

        // ------------------------------------------------------------------
        // Screens: files
        // ------------------------------------------------------------------

        private Panel BuildFiles()
        {
            files = new Panel();
            files.BackColor = Theme.Bg;

            Label title = Theme.MakeLabel("Файлы", Theme.H1, Theme.Ink, Theme.Bg, CardX, 14, 500, 32);
            files.Controls.Add(title);
            Label subtitle = Theme.MakeLabel("Передача файлов между компьютерами", Theme.Small, Theme.Muted, Theme.Bg, CardX, 50, 540, 18);
            files.Controls.Add(subtitle);

            RoundedButton send = new RoundedButton();
            send.Kind = ButtonKind.Primary;
            send.Text = "Отправить файлы";
            send.Icon = Glyph.Upload;
            send.Size = new Size(176, 40);
            send.Location = new Point(CardX + CardW - 176, 20);
            send.SurfaceColor = Theme.Bg;
            send.Click += delegate { ChooseAndSendFiles(); };
            files.Controls.Add(send);

            dropZone = new DropZone();
            dropZone.Location = new Point(CardX, 84);
            dropZone.Size = new Size(CardW, 300);
            files.Controls.Add(dropZone);

            IconBadge dropIcon = new IconBadge();
            dropIcon.Icon = Glyph.Download;
            dropIcon.SurfaceColor = Theme.Card;
            dropIcon.FillColor = Theme.AccentDim;
            dropIcon.IconColor = Theme.Accent;
            dropIcon.Weight = 1.6f;
            dropIcon.Size = new Size(56, 56);
            dropIcon.Location = new Point(CardW / 2 - 28, 62);
            dropZone.Controls.Add(dropIcon);

            dropTitle = Theme.MakeLabel("Перетащите файлы сюда", Theme.Drop, Theme.Ink, Theme.Card, 40, 132, CardW - 80, 28);
            dropTitle.TextAlign = ContentAlignment.MiddleCenter;
            dropZone.Controls.Add(dropTitle);

            dropSub = Theme.MakeLabel("Файлы отправятся на подключённый компьютер.", Theme.Body, Theme.Muted, Theme.Card, 40, 164, CardW - 80, 20);
            dropSub.TextAlign = ContentAlignment.MiddleCenter;
            dropZone.Controls.Add(dropSub);

            saveDirLabel = Theme.MakeLabel("", Theme.Meta, Theme.Muted, Theme.Card, 40, 226, CardW - 264, 18);
            saveDirLabel.AutoEllipsis = true;
            saveDirLabel.TextAlign = ContentAlignment.MiddleLeft;
            dropZone.Controls.Add(saveDirLabel);

            RoundedButton chooseDir = new RoundedButton();
            chooseDir.Kind = ButtonKind.Ghost;
            chooseDir.Text = "Выбрать папку…";
            chooseDir.Icon = Glyph.Folder;
            chooseDir.Font = Theme.SmallBold;
            chooseDir.Size = new Size(176, 32);
            chooseDir.Location = new Point(CardW - 40 - 176, 219);
            chooseDir.SurfaceColor = Theme.Card;
            chooseDir.Click += delegate { ChooseDownloadFolder(); };
            dropZone.Controls.Add(chooseDir);
            UpdateSaveDirLabel();

            Label transfersCaption = Theme.MakeLabel("Последние передачи", Theme.H3, Theme.Ink, Theme.Bg, CardX, 408, 300, 20);
            files.Controls.Add(transfersCaption);
            transfersCount = Theme.MakeLabel("", Theme.Small, Theme.Muted, Theme.Bg, CardX + CardW - 160 - 240, 410, 230, 18);
            transfersCount.TextAlign = ContentAlignment.MiddleRight;
            files.Controls.Add(transfersCount);

            RoundedButton openFolder = new RoundedButton();
            openFolder.Kind = ButtonKind.Ghost;
            openFolder.Text = "Открыть папку";
            openFolder.Icon = Glyph.Folder;
            openFolder.Size = new Size(160, 36);
            openFolder.Location = new Point(CardX + CardW - 160, 400);
            openFolder.SurfaceColor = Theme.Bg;
            openFolder.Click += delegate { OpenTransferFolder(); };
            files.Controls.Add(openFolder);

            transfersCard = new RoundedPanel();
            transfersCard.Radius = Theme.CardRadius;
            transfersCard.Fill = Theme.Card;
            transfersCard.SurfaceColor = Theme.Bg;
            transfersCard.DrawBorder = false;
            transfersCard.Location = new Point(CardX, 436);
            transfersCard.Size = new Size(CardW, 216);
            files.Controls.Add(transfersCard);

            transferRows = new TransferRow[3];
            for (int i = 0; i < transferRows.Length; i++)
            {
                TransferRow row = new TransferRow();
                row.Location = new Point(10, 6 + i * 68);
                row.Size = new Size(CardW - 20, 68);
                row.Visible = false;
                transfersCard.Controls.Add(row);
                transferRows[i] = row;
            }

            transfersEmpty = Theme.MakeLabel("Пока ничего не передавали", Theme.Body, Theme.Muted, Theme.Card, 0, 40, CardW, 24);
            transfersEmpty.TextAlign = ContentAlignment.MiddleCenter;
            transfersCard.Controls.Add(transfersEmpty);
            Label transfersEmptyHint = Theme.MakeLabel("Перетащите файл в окно или нажмите «Отправить файлы»", Theme.Small, Theme.Muted, Theme.Card, 0, 66, CardW, 20);
            transfersEmptyHint.TextAlign = ContentAlignment.MiddleCenter;
            transfersEmptyHint.Name = "transfersEmptyHint";
            transfersCard.Controls.Add(transfersEmptyHint);

            // Dropping works on the whole screen and every child control.
            EnableDrop(files);
            return files;
        }

        private void EnableDrop(Control control)
        {
            control.AllowDrop = true;
            control.DragEnter += OnDragEnterAny;
            control.DragOver += OnDragOverAny;
            control.DragLeave += OnDragLeaveAny;
            control.DragDrop += OnDragDropAny;
            foreach (Control child in control.Controls)
            {
                EnableDrop(child);
            }
        }

        private void OnDragEnterAny(object sender, DragEventArgs e)
        {
            if (!e.Data.GetDataPresent(DataFormats.FileDrop)) return;
            e.Effect = DragDropEffects.Copy;
            localDrag = true;
            UpdateDropVisual();
        }

        private void OnDragOverAny(object sender, DragEventArgs e)
        {
            if (!e.Data.GetDataPresent(DataFormats.FileDrop)) return;
            e.Effect = DragDropEffects.Copy;
        }

        private void OnDragLeaveAny(object sender, EventArgs e)
        {
            localDrag = false;
            UpdateDropVisual();
        }

        private void OnDragDropAny(object sender, DragEventArgs e)
        {
            localDrag = false;
            UpdateDropVisual();
            string[] files = e.Data.GetData(DataFormats.FileDrop) as string[];
            if (files != null && files.Length > 0) SendPaths(files);
        }

        private void UpdateDropVisual()
        {
            if (dropZone == null) return;
            bool bridge = state.Drag != null && state.Drag.Active;
            bool active = localDrag || bridge;
            dropZone.SetDragging(active);
            if (bridge)
            {
                dropTitle.Text = "Отпустите, чтобы принять " + HumanFiles(state.Drag.Files);
                dropSub.Text = "Файлы сохранятся в выбранную папку.";
            }
            else if (localDrag)
            {
                dropTitle.Text = "Отпустите, чтобы отправить";
                dropSub.Text = "Файлы отправятся на подключённый компьютер.";
            }
            else
            {
                dropTitle.Text = "Перетащите файлы сюда";
                dropSub.Text = "Файлы отправятся на подключённый компьютер.";
            }
        }

        private void ChooseAndSendFiles()
        {
            if (demo)
            {
                SendPaths(new string[] { @"C:\Users\me\Documents\presentation.pdf", @"C:\Users\me\Downloads\photos.zip" });
                return;
            }
            try
            {
                using (OpenFileDialog dialog = new OpenFileDialog())
                {
                    dialog.Title = "Отправить файлы на второй компьютер";
                    dialog.Multiselect = true;
                    dialog.Filter = "Все файлы|*.*";
                    dialog.CheckFileExists = true;
                    if (dialog.ShowDialog(this) != DialogResult.OK) return;
                    SendPaths(dialog.FileNames);
                }
            }
            catch (Exception error)
            {
                ShowToast("Не удалось выбрать файлы: " + error.Message, Theme.Danger);
            }
        }

        private void SendPaths(string[] paths)
        {
            if (paths == null || paths.Length == 0) return;
            List<string> absolute = new List<string>();
            foreach (string path in paths)
            {
                if (string.IsNullOrEmpty(path)) continue;
                try
                {
                    string full = Path.GetFullPath(path);
                    if (demo) absolute.Add(full);
                    else if (File.Exists(full) || Directory.Exists(full)) absolute.Add(full);
                }
                catch (Exception error)
                {
                    log.Append("send: cannot resolve \"" + path + "\": " + Errors.Describe(error));
                }
            }
            if (absolute.Count == 0)
            {
                ShowToast("Не удалось прочитать выбранные файлы", Theme.Danger);
                return;
            }
            if (state.Peer == null)
            {
                ShowToast("Сначала подключите второй компьютер", Theme.Danger);
                return;
            }

            Dictionary<string, object> args = new Dictionary<string, object>();
            args["paths"] = absolute.ToArray();
            ShowToast("Отправляю " + HumanFiles(absolute.Count) + "…", Theme.Accent);
            string[] sent = absolute.ToArray();
            RunCommand("send", args, delegate(ControlReply reply)
            {
                if (reply.Ok)
                {
                    TransferRecord optimistic = new TransferRecord();
                    optimistic.Id = -1;
                    optimistic.Direction = "send";
                    optimistic.Files = sent.Length;
                    optimistic.Status = "pending";
                    optimistic.Detail = Path.GetFileName(sent[0]) + (sent.Length > 1 ? " + " + (sent.Length - 1) : "");
                    long total = 0;
                    foreach (string path in sent)
                    {
                        try { if (File.Exists(path)) total += new FileInfo(path).Length; }
                        catch (Exception error)
                        {
                            log.Append("send: cannot size \"" + path + "\": " + Errors.Describe(error));
                        }
                    }
                    optimistic.TotalBytes = total;
                    if (!demo) state.Transfers.Add(optimistic);
                    ShowToast(HumanFiles(sent.Length) + " в очереди", Theme.Accent);
                    ApplyState(state);
                    RequestStatus();
                }
                else
                {
                    ShowToast(Fmt.Error(reply.Error), Theme.Danger);
                }
            });
        }

        private void OpenTransferFolder()
        {
            try
            {
                string folder = TransferFolder();
                Directory.CreateDirectory(folder);
                Process.Start("explorer.exe", "\"" + folder + "\"");
            }
            catch (Exception error)
            {
                ShowToast("Не удалось открыть папку: " + error.Message, Theme.Danger);
            }
        }

        private void ChooseDownloadFolder()
        {
            if (demo)
            {
                ShowToast("В демо-режиме папка не меняется", Theme.Muted);
                return;
            }
            if (!ConfigFile.Exists(dataDir))
            {
                ShowToast("Папку можно выбрать после первого запуска движка: config.toml ещё не создан", Theme.Muted);
                return;
            }
            using (FolderBrowserDialog dialog = new FolderBrowserDialog())
            {
                dialog.Description = "Куда сохранять принятые файлы";
                dialog.ShowNewFolderButton = true;
                try
                {
                    string current = TransferFolder();
                    Directory.CreateDirectory(current);
                    dialog.SelectedPath = current;
                }
                catch (Exception error)
                {
                    log.Append("files: cannot prepare the current download folder: " + Errors.Describe(error));
                }
                if (dialog.ShowDialog(this) != DialogResult.OK) return;
                string chosen = dialog.SelectedPath;
                if (string.IsNullOrEmpty(chosen)) return;
                if (ConfigFile.SetDownloadDir(dataDir, chosen))
                {
                    UpdateSaveDirLabel();
                    ShowToast("Принятые файлы будут сохраняться в " + chosen + " (каждая передача — в отдельной подпапке)", Theme.Accent);
                }
                else
                {
                    ShowToast("Не удалось сохранить папку в config.toml", Theme.Danger);
                }
            }
        }

        private void UpdateSaveDirLabel()
        {
            if (saveDirLabel == null) return;
            string folder = TransferFolder();
            saveDirLabel.Text = "Сохранять в: " + folder;
        }

        private string TransferFolder()
        {
            if (!demo)
            {
                string configured = ConfigFile.ReadDownloadDir(dataDir);
                if (!string.IsNullOrEmpty(configured)) return configured;
                // Same default the engine uses when files.download_dir is unset.
                return Path.Combine(dataDir, "transfers");
            }
            string profile = Environment.GetFolderPath(Environment.SpecialFolder.UserProfile);
            if (string.IsNullOrEmpty(profile)) profile = appDir;
            return Path.Combine(profile, "Downloads", "Tandem");
        }

        private void UpdateTransfers()
        {
            List<TransferRecord> sorted = new List<TransferRecord>();
            foreach (TransferRecord transfer in state.Transfers) sorted.Add(transfer);
            sorted.Sort(delegate(TransferRecord a, TransferRecord b)
            {
                int weightA = TransferWeight(a);
                int weightB = TransferWeight(b);
                if (weightA != weightB) return weightA - weightB;
                if (a.Id == b.Id) return 0;
                return a.Id > b.Id ? -1 : 1;
            });

            int active = 0;
            foreach (TransferRecord transfer in sorted)
            {
                if (transfer.Status == "active" || transfer.Status == "pending") active++;
            }
            if (transfersCount != null)
            {
                transfersCount.Text = sorted.Count == 0 ? "" : HumanTransfers(sorted.Count) + " · активных " + active;
            }
            transfersEmpty.Visible = sorted.Count == 0;
            Control[] all = transfersCard.Controls.Find("transfersEmptyHint", false);
            foreach (Control hint in all) hint.Visible = sorted.Count == 0;

            int shownRows = Math.Min(transferRows.Length, sorted.Count);
            transfersCard.Height = sorted.Count == 0 ? S(140) : S(12) + shownRows * S(68);
            for (int i = 0; i < transferRows.Length; i++)
            {
                bool show = i < sorted.Count;
                transferRows[i].Visible = show;
                if (show)
                {
                    transferRows[i].Bind(sorted[i], i == Math.Min(transferRows.Length, sorted.Count) - 1);
                }
            }
        }

        private static int TransferWeight(TransferRecord transfer)
        {
            if (transfer.Status == "active") return 0;
            if (transfer.Status == "pending") return 1;
            if (transfer.Status == "failed") return 3;
            return 2;
        }

        // ------------------------------------------------------------------
        // Screens: settings
        // ------------------------------------------------------------------

        private Panel BuildSettings()
        {
            Panel settings = new Panel();
            settings.BackColor = Theme.Bg;
            settings.AutoScroll = true;

            Label title = Theme.MakeLabel("Настройки", Theme.H1, Theme.Ink, Theme.Bg, CardX, 14, 500, 32);
            settings.Controls.Add(title);
            Label subtitle = Theme.MakeLabel("Экраны, общий буфер и диагностика", Theme.Small, Theme.Muted, Theme.Bg, CardX, 50, 540, 18);
            settings.Controls.Add(subtitle);

            // One group for this computer: role, screen, theme, autostart.
            RoundedPanel thisPc = new RoundedPanel();
            thisPc.Radius = Theme.CardRadius;
            thisPc.Fill = Theme.Card;
            thisPc.SurfaceColor = Theme.Bg;
            thisPc.DrawBorder = false;
            thisPc.Location = new Point(CardX, 84);
            thisPc.Size = new Size(CardW, 264);
            settings.Controls.Add(thisPc);

            thisPc.Controls.Add(Theme.MakeLabel("Роль этого компьютера", Theme.H3, Theme.Ink, Theme.Card, 24, 12, 340, 18));
            thisPc.Controls.Add(Theme.MakeLabel("Применяется сразу · движок перезапустится", Theme.Small, Theme.Muted, Theme.Card, 24, 32, 340, 16));

            roleSegmented = new Segmented();
            roleSegmented.Items = new string[] { "Главный ПК", "Второй ПК" };
            roleSegmented.SurfaceColor = Theme.Card;
            roleSegmented.Size = new Size(320, 34);
            roleSegmented.Location = new Point(CardW - 24 - 320, 21);
            roleSegmented.SelectedIndex = role == "secondary" ? 1 : 0;
            roleSegmented.SelectionChanged += delegate { OnRoleChosen(); };
            thisPc.Controls.Add(roleSegmented);

            thisPc.Controls.Add(Theme.Divider(Theme.Card, 20, 76, CardW - 40));

            settingsLayoutTitle = Theme.MakeLabel("Второй экран", Theme.H3, Theme.Ink, Theme.Card, 24, 86, 300, 18);
            thisPc.Controls.Add(settingsLayoutTitle);
            settingsLayoutHint = Theme.MakeLabel("Где находится второй компьютер", Theme.Small, Theme.Muted, Theme.Card, 24, 106, 320, 16);
            thisPc.Controls.Add(settingsLayoutHint);

            settingsLayout = new Segmented();
            settingsLayout.Items = new string[] { "Слева", "Справа", "Сверху", "Снизу" };
            settingsLayout.SurfaceColor = Theme.Card;
            settingsLayout.Size = new Size(320, 34);
            settingsLayout.Location = new Point(CardW - 24 - 320, 89);
            settingsLayout.SelectedIndex = 1;
            settingsLayout.SelectionChanged += delegate(object sender, EventArgs args)
            {
                Segmented source = (Segmented)sender;
                string side = SideOfIndex(source.SelectedIndex);
                OnLayoutChosen(side);
            };
            thisPc.Controls.Add(settingsLayout);
            layoutSegments.Add(settingsLayout);

            thisPc.Controls.Add(Theme.Divider(Theme.Card, 20, 140, CardW - 40));

            thisPc.Controls.Add(Theme.MakeLabel("Оформление", Theme.Body, Theme.Ink, Theme.Card, 24, 150, 300, 20));
            thisPc.Controls.Add(Theme.MakeLabel("Применится после перезапуска", Theme.Small, Theme.Muted, Theme.Card, 24, 170, 340, 16));

            themeSegmented = new Segmented();
            themeSegmented.Items = new string[] { "Светлая", "Тёмная", "Системная" };
            themeSegmented.SurfaceColor = Theme.Card;
            themeSegmented.Size = new Size(320, 34);
            themeSegmented.Location = new Point(CardW - 24 - 320, 153);
            themeSegmented.SelectedIndex = Theme.Preference == "dark" ? 1 : (Theme.Preference == "system" ? 2 : 0);
            themeSegmented.SelectionChanged += delegate { OnThemeChosen(); };
            thisPc.Controls.Add(themeSegmented);

            thisPc.Controls.Add(Theme.Divider(Theme.Card, 20, 200, CardW - 40));

            thisPc.Controls.Add(Theme.MakeLabel("Запуск при входе", Theme.Body, Theme.Ink, Theme.Card, 24, 212, 300, 20));
            autostartStatus = Theme.MakeLabel("", Theme.Small, Theme.Muted, Theme.Card, 24, 232, 420, 16);
            thisPc.Controls.Add(autostartStatus);

            autostart = new Toggle();
            autostart.SurfaceColor = Theme.Card;
            autostart.Location = new Point(CardW - 24 - 44, 216);
            autostart.CheckedChanged += delegate { OnAutostartToggle(); };
            thisPc.Controls.Add(autostart);

            // Clipboard group.
            RoundedPanel clipboard = new RoundedPanel();
            clipboard.Radius = Theme.CardRadius;
            clipboard.Fill = Theme.Card;
            clipboard.SurfaceColor = Theme.Bg;
            clipboard.DrawBorder = false;
            clipboard.Location = new Point(CardX, 364);
            clipboard.Size = new Size(CardW, 152);
            settings.Controls.Add(clipboard);

            clipboard.Controls.Add(Theme.MakeLabel("Общий буфер обмена", Theme.H3, Theme.Ink, Theme.Card, 24, 10, 300, 18));
            clipHint = Theme.MakeLabel("Что синхронизировать между компьютерами", Theme.Small, Theme.Muted, Theme.Card, 24, 30, 500, 16);
            clipboard.Controls.Add(clipHint);

            clipboard.Controls.Add(Theme.Divider(Theme.Card, 20, 56, CardW - 40));

            clipboard.Controls.Add(Theme.MakeLabel("Текст", Theme.Body, Theme.Ink, Theme.Card, 24, 64, 260, 20));
            clipboard.Controls.Add(Theme.MakeLabel("Скопированный текст и ссылки", Theme.Small, Theme.Muted, Theme.Card, 24, 82, 360, 16));
            clipTextToggle = new Toggle();
            clipTextToggle.SurfaceColor = Theme.Card;
            clipTextToggle.Location = new Point(CardW - 24 - 44, 66);
            clipTextToggle.CheckedChanged += delegate { OnClipboardToggle(); };
            clipboard.Controls.Add(clipTextToggle);

            clipboard.Controls.Add(Theme.Divider(Theme.Card, 20, 104, CardW - 40));

            clipboard.Controls.Add(Theme.MakeLabel("Файлы", Theme.Body, Theme.Ink, Theme.Card, 24, 112, 260, 20));
            clipboard.Controls.Add(Theme.MakeLabel("Скопированные файлы и папки", Theme.Small, Theme.Muted, Theme.Card, 24, 130, 360, 16));
            clipFilesToggle = new Toggle();
            clipFilesToggle.SurfaceColor = Theme.Card;
            clipFilesToggle.Location = new Point(CardW - 24 - 44, 114);
            clipFilesToggle.CheckedChanged += delegate { OnClipboardToggle(); };
            clipboard.Controls.Add(clipFilesToggle);

            // Diagnostics group.
            RoundedPanel diagnostics = new RoundedPanel();
            diagnostics.Radius = Theme.CardRadius;
            diagnostics.Fill = Theme.Card;
            diagnostics.SurfaceColor = Theme.Bg;
            diagnostics.DrawBorder = false;
            diagnostics.Location = new Point(CardX, 532);
            diagnostics.Size = new Size(CardW, 144);
            settings.Controls.Add(diagnostics);

            diagnostics.Controls.Add(Theme.MakeLabel("Диагностика", Theme.H3, Theme.Ink, Theme.Card, 24, 10, 300, 18));
            diagInfo = Theme.MakeLabel("Порт управления: —", Theme.Meta, Theme.Muted, Theme.Card, 24, 30, 600, 16);
            diagnostics.Controls.Add(diagInfo);

            RoundedButton firewall = new RoundedButton();
            firewall.Kind = ButtonKind.Ghost;
            firewall.Text = "Разрешить в брандмауэре";
            firewall.Icon = Glyph.Shield;
            firewall.TextColor = Theme.Ink;
            firewall.Size = new Size(220, 36);
            firewall.Location = new Point(24, 52);
            firewall.SurfaceColor = Theme.Card;
            firewall.Click += delegate { FixFirewall(); };
            diagnostics.Controls.Add(firewall);

            RoundedButton showLog = new RoundedButton();
            showLog.Kind = ButtonKind.Ghost;
            showLog.Text = "Журнал";
            showLog.Icon = Glyph.Files;
            showLog.Size = new Size(112, 36);
            showLog.Location = new Point(256, 52);
            showLog.SurfaceColor = Theme.Card;
            showLog.Click += delegate { ShowLog(); };
            diagnostics.Controls.Add(showLog);

            RoundedButton restart = new RoundedButton();
            restart.Kind = ButtonKind.Secondary;
            restart.Text = "Перезапустить движок";
            restart.Icon = Glyph.Refresh;
            restart.Size = new Size(190, 36);
            restart.Location = new Point(CardW - 24 - 190, 52);
            restart.SurfaceColor = Theme.Card;
            restart.Click += delegate { RestartEngine(); };
            diagnostics.Controls.Add(restart);

            RoundedButton stopEngine = new RoundedButton();
            stopEngine.Kind = ButtonKind.Danger;
            stopEngine.Text = "Остановить движок";
            stopEngine.Icon = Glyph.Power;
            stopEngine.Size = new Size(196, 36);
            stopEngine.Location = new Point(24, 96);
            stopEngine.SurfaceColor = Theme.Card;
            stopEngine.Click += delegate { StopEngineFromSettings(); };
            diagnostics.Controls.Add(stopEngine);

            Label stopHint = Theme.MakeLabel(
                "Останавливает и движок, запущенный отдельно от Tandem. Выход из окна этого не делает.",
                Theme.Small, Theme.Muted, Theme.Card, 236, 96, 452, 36);
            diagnostics.Controls.Add(stopHint);

            return settings;
        }

        private void LoadLocalPreferences()
        {
            if (demo)
            {
                suppressClipboardWrite = true;
                clipTextToggle.Checked = true;
                clipFilesToggle.Checked = true;
                suppressClipboardWrite = false;
                suppressAutostartWrite = true;
                autostart.Checked = true;
                suppressAutostartWrite = false;
                UpdateAutostartStatus();
                return;
            }
            try
            {
                Dictionary<string, bool> clipboard = ConfigFile.ReadSection(dataDir, "clipboard");
                bool enabled = true;
                if (clipboard.ContainsKey("enabled")) enabled = clipboard["enabled"];

                bool text = true;
                if (clipboard.ContainsKey("text")) text = clipboard["text"];
                bool filesValue = true;
                if (clipboard.ContainsKey("files")) filesValue = clipboard["files"];

                suppressClipboardWrite = true;
                clipTextToggle.Checked = text;
                clipFilesToggle.Checked = filesValue;
                suppressClipboardWrite = false;

                clipTextToggle.Enabled = enabled;
                clipFilesToggle.Enabled = enabled;
                if (!enabled)
                {
                    clipHint.Text = "Общий буфер выключен в настройках движка";
                    clipHint.ForeColor = Theme.Warn;
                }

                suppressAutostartWrite = true;
                autostart.Checked = Autostart.IsEnabled();
                suppressAutostartWrite = false;
                UpdateAutostartStatus();
            }
            catch (Exception error)
            {
                log.Append("settings: cannot load local preferences: " + Errors.Describe(error));
            }
        }

        private void ApplyRoleSelection()
        {
            if (roleSegmented == null) return;
            suppressRoleChange = true;
            roleSegmented.SetSelected(role == "secondary" ? 1 : 0, false);
            suppressRoleChange = false;
        }

        private void UpdateLayoutAvailability()
        {
            bool isPrimary = role == "primary";
            if (settingsLayoutHint != null)
            {
                settingsLayoutHint.Text = isPrimary
                    ? "Где находится второй компьютер"
                    : "Задаётся на главном компьютере";
                settingsLayoutHint.ForeColor = Theme.Muted;
            }
            if (settingsLayoutTitle != null)
            {
                settingsLayoutTitle.ForeColor = isPrimary ? Theme.Ink : Theme.Muted;
            }
            if (settingsLayout != null)
            {
                settingsLayout.Enabled = isPrimary;
                settingsLayout.Invalidate();
            }
            if (homeLayout != null)
            {
                homeLayout.Enabled = isPrimary;
            }
            if (homeLayoutHint != null)
            {
                homeLayoutHint.Text = isPrimary
                    ? "Где находится второй компьютер"
                    : "Задаётся на главном компьютере";
                homeLayoutHint.ForeColor = Theme.Muted;
            }
        }

        private void OnThemeChosen()
        {
            if (suppressThemeChange || themeSegmented == null) return;
            string wanted = themeSegmented.SelectedIndex == 1 ? "dark"
                : (themeSegmented.SelectedIndex == 2 ? "system" : "light");
            if (wanted == Theme.Preference) return;

            if (demo)
            {
                Environment.SetEnvironmentVariable("TANDEM_DEMO_THEME", wanted);
                ShowToast("Перезапускаю Tandem…", Theme.Muted);
                RestartApplication();
                return;
            }

            if (!ConfigFile.Exists(dataDir))
            {
                // No config yet: do not create a partial one that the daemon
                // would have to migrate. Keep the choice for this process tree.
                Environment.SetEnvironmentVariable("TANDEM_UI_THEME", wanted);
                ShowToast("Настройки ещё не созданы — тема останется до закрытия Tandem", Theme.Muted);
                RestartApplication();
                return;
            }

            if (!ConfigFile.SetUiTheme(dataDir, wanted))
            {
                suppressThemeChange = true;
                themeSegmented.SetSelected(Theme.Preference == "dark" ? 1 : (Theme.Preference == "system" ? 2 : 0), false);
                suppressThemeChange = false;
                ShowToast("Не удалось сохранить тему в настройках", Theme.Danger);
                return;
            }

            Environment.SetEnvironmentVariable("TANDEM_UI_THEME", wanted);
            ShowToast("Перезапускаю Tandem с выбранной темой…", Theme.Muted);
            RestartApplication();
        }

        private void OnRoleChosen()
        {
            if (suppressRoleChange || roleSegmented == null) return;
            string wanted = roleSegmented.SelectedIndex == 1 ? "secondary" : "primary";
            if (wanted == role) return;

            if (demo)
            {
                demoEngine.SetRole(wanted);
                role = wanted;
                state.Role = wanted;
                ApplyRoleSelection();
                ApplyState(demoEngine.Current);
                ShowToast("Демо-режим: роль изменена", Theme.Muted);
                return;
            }

            // The role only takes effect after an engine restart. Decide that
            // before touching config.toml: writing "secondary" while the adopted
            // engine keeps serving as "primary" leaves the file lying about the
            // running role.
            string previousRole = role;
            if (engineAdopted && daemon == null && engineOnline)
            {
                string actual = !string.IsNullOrEmpty(state.Role) ? state.Role : previousRole;
                role = actual;
                ApplyRoleSelection();
                ShowToast("Роль не изменена: движок запущен отдельно. Остановите его в настройках.",
                    Theme.Danger);
                log.Append("role: change refused because the live engine was not started by this GUI");
                return;
            }
            if (engineStopping)
            {
                ApplyRoleSelection();
                ShowToast("Дождитесь остановки движка", Theme.Muted);
                return;
            }

            if (!ConfigFile.SetRole(dataDir, wanted))
            {
                ShowToast("Не удалось сохранить настройки", Theme.Danger);
                ApplyRoleSelection();
                return;
            }

            role = wanted;
            state.Role = wanted;
            awaiting = false;
            awaitingName = null;
            ApplyRoleSelection();
            ApplyState(state);
            ShowToast(wanted == "secondary"
                ? "Роль: второй ПК · перезапускаю движок"
                : "Роль: главный ПК · перезапускаю движок", Theme.Accent);
            if (RestartEngine()) return;

            // Defensive: the restart refused (the engine state changed under us),
            // so roll the file back instead of letting it disagree with reality.
            role = previousRole;
            state.Role = previousRole;
            bool reverted = ConfigFile.SetRole(dataDir, previousRole);
            log.Append(reverted
                ? "role: reverted config.toml to \"" + previousRole + "\" after a refused restart"
                : "role: could not revert config.toml after a refused restart");
            ApplyRoleSelection();
            ApplyState(state);
            ShowToast(reverted
                ? "Роль не изменена: движок запущен отдельно"
                : "Роль не изменена; проверьте config.toml", Theme.Danger);
        }

        private void OnClipboardToggle()
        {
            if (suppressClipboardWrite) return;
            bool text = clipTextToggle.Checked;
            bool filesValue = clipFilesToggle.Checked;
            if (demo)
            {
                ShowToast("Демо-режим: настройка не сохраняется", Theme.Muted);
                return;
            }
            bool ok = ConfigFile.SetBool(dataDir, "clipboard", "text", text) &&
                      ConfigFile.SetBool(dataDir, "clipboard", "files", filesValue);
            if (ok)
            {
                clipHint.Text = "Сохранено · применится после перезапуска движка";
                clipHint.ForeColor = Theme.Faint;
                ShowToast("Настройка буфера сохранена", Theme.Accent);
            }
            else
            {
                ShowToast("Не удалось сохранить настройки", Theme.Danger);
            }
        }

        private void OnAutostartToggle()
        {
            if (suppressAutostartWrite) return;
            if (demo)
            {
                ShowToast("Демо-режим: реестр не изменяется", Theme.Muted);
                UpdateAutostartStatus();
                return;
            }
            bool wanted = autostart.Checked;
            if (!Autostart.Set(wanted))
            {
                suppressAutostartWrite = true;
                autostart.Checked = Autostart.IsEnabled();
                suppressAutostartWrite = false;
                ShowToast("Не удалось изменить автозапуск", Theme.Danger);
                return;
            }
            UpdateAutostartStatus();
            ShowToast(wanted ? "Tandem будет запускаться с Windows" : "Автозапуск отключён",
                wanted ? Theme.Accent : Theme.Muted);
        }

        private void UpdateAutostartStatus()
        {
            if (autostartStatus == null) return;
            if (demo)
            {
                autostartStatus.Text = autostart.Checked ? "Включено (демо)" : "Выключено (демо)";
                return;
            }
            autostartStatus.Text = autostart.Checked
                ? "Включено · запускается вместе с Windows"
                : "Выключено";
        }

        private void ShowLog()
        {
            string text = log.Text();
            if (string.IsNullOrEmpty(text))
            {
                text = demo ? "Демо-режим: движок не запускался." : "Журнал пуст. Движок пока ничего не сообщил.";
            }
            using (LogDialog dialog = new LogDialog(text, UiScale, DialogMetrics.WorkingArea(this)))
            {
                dialog.ShowDialog(this);
            }
        }

        /// <summary>
        /// Adds the inbound allow rules for the engine. Only the Private profile
        /// is opened: Public would expose the port in cafés and airports, and
        /// the auto-accept path needs no user gesture there.
        /// The elevated script writes its own result file because a shell-executed
        /// process cannot have its stdout redirected.
        /// </summary>
        private void FixFirewall()
        {
            if (demo)
            {
                ShowToast("Демо-режим: брандмауэр не меняется", Theme.Muted);
                return;
            }
            string engine = exePath;
            if (string.IsNullOrEmpty(engine) || !File.Exists(engine))
            {
                ShowToast("Движок не найден. Перезапустите Tandem.", Theme.Danger);
                return;
            }

            string temp = Path.GetTempPath();
            string scriptPath = Path.Combine(temp, "tandem-fix-firewall.ps1");
            string resultPath = Path.Combine(temp, "tandem-fix-firewall.txt");
            try
            {
                if (File.Exists(resultPath)) File.Delete(resultPath);
            }
            catch (Exception error)
            {
                log.Append("firewall: could not clear the previous result file: " + Errors.Describe(error));
            }

            try
            {
                File.WriteAllText(scriptPath, BuildFirewallScript(engine, resultPath), new UTF8Encoding(true));
                ProcessStartInfo info = new ProcessStartInfo();
                info.FileName = "powershell.exe";
                info.Arguments = "-NoProfile -ExecutionPolicy Bypass -File \"" + scriptPath + "\"";
                info.Verb = "runas";
                info.UseShellExecute = true;
                info.WindowStyle = ProcessWindowStyle.Hidden;

                Process elevated = Process.Start(info);
                // The result is reported when the script finishes, not on start:
                // a spawn is not a success.
                ShowToast("Подтвердите запрос администратора — правило будет добавлено", Theme.Accent);
                ThreadPool.QueueUserWorkItem(delegate { WaitForFirewall(elevated, resultPath); });
            }
            catch (System.ComponentModel.Win32Exception error)
            {
                // 1223 = ERROR_CANCELLED: the user declined the UAC prompt.
                if (error.NativeErrorCode == 1223)
                {
                    // Nothing was changed: let the next launch offer the rule again.
                    FirewallPrefs.ClearPrompted();
                    ShowToast("Правило не добавлено: запрос администратора отменён", Theme.Muted);
                    log.Append("firewall: elevation cancelled by the user; " +
                        "the offer will be repeated on the next launch");
                }
                else
                {
                    FirewallPrefs.ClearPrompted();
                    ShowToast("Не удалось изменить брандмауэр: " + error.Message, Theme.Danger);
                    log.Append("firewall: elevation failed (" + error.NativeErrorCode + "): " +
                        Errors.Describe(error));
                }
            }
            catch (Exception error)
            {
                FirewallPrefs.ClearPrompted();
                ShowToast("Не удалось изменить брандмауэр: " + error.Message, Theme.Danger);
                log.Append("firewall: could not start the script: " + Errors.Describe(error));
            }
        }

        /// <summary>
        /// PowerShell that touches only Tandem's own rules: Block rules are
        /// filtered by the engine executable path (never by a name wildcard, so
        /// a foreign "tandem-something" rule survives), and the allow rules use
        /// the Private profile only.
        /// </summary>
        private static string BuildFirewallScript(string engine, string resultPath)
        {
            string quotedEngine = engine.Replace("'", "''");
            string quotedResult = resultPath.Replace("'", "''");
            return "$ErrorActionPreference='Stop'\r\n" +
                "$engine='" + quotedEngine + "'\r\n" +
                "$result='" + quotedResult + "'\r\n" +
                "try {\r\n" +
                "  Get-NetFirewallApplicationFilter -Program $engine -ErrorAction SilentlyContinue |\r\n" +
                "    Get-NetFirewallRule -ErrorAction SilentlyContinue |\r\n" +
                "    Where-Object { $_.Direction -eq 'Inbound' -and $_.Action -eq 'Block' } |\r\n" +
                "    Remove-NetFirewallRule -ErrorAction SilentlyContinue\r\n" +
                "  foreach ($p in @(@{N='Tandem TCP 24800';P='TCP';L=24800},@{N='Tandem UDP 24801';P='UDP';L=24801})) {\r\n" +
                "    Get-NetFirewallRule -DisplayName $p.N -ErrorAction SilentlyContinue | Remove-NetFirewallRule -ErrorAction SilentlyContinue\r\n" +
                "    New-NetFirewallRule -DisplayName $p.N -Direction Inbound -Action Allow -Protocol $p.P -LocalPort $p.L " +
                "-Program $engine -Profile Private -Enabled True | Out-Null\r\n" +
                "  }\r\n" +
                "  'ok' | Set-Content -Path $result -Encoding UTF8\r\n" +
                "  exit 0\r\n" +
                "} catch {\r\n" +
                "  $_.Exception.Message | Set-Content -Path $result -Encoding UTF8\r\n" +
                "  exit 1\r\n" +
                "}\r\n";
        }

        /// <summary>Runs on a worker thread: waits for the elevated script and reports.</summary>
        private void WaitForFirewall(Process elevated, string resultPath)
        {
            int exitCode = -1;
            string detail = "";
            try
            {
                if (elevated == null)
                {
                    detail = "брандмауэр: не удалось получить процесс сценария";
                }
                else
                {
                    if (!elevated.WaitForExit(120000))
                    {
                        detail = "Сценарий брандмауэра не завершился за 2 минуты";
                    }
                    else
                    {
                        exitCode = elevated.ExitCode;
                    }
                    elevated.Dispose();
                }
            }
            catch (Exception error)
            {
                detail = "брандмауэр: ошибка ожидания сценария: " + Errors.Describe(error);
            }

            if (exitCode != 0 && detail.Length == 0)
            {
                detail = "сценарий завершился с кодом " + exitCode;
            }
            string scriptResult = "";
            try
            {
                if (File.Exists(resultPath)) scriptResult = File.ReadAllText(resultPath, Encoding.UTF8).Trim();
            }
            catch (Exception error)
            {
                log.Append("firewall: could not read the result file: " + Errors.Describe(error));
            }

            bool ok = exitCode == 0;
            if (detail.Length == 0 && scriptResult.Length > 0 && scriptResult != "ok") detail = scriptResult;
            if (ok)
            {
                log.Append("firewall: allow rules updated (profile Private)");
            }
            else
            {
                // The rule was not added; let the one-time offer run again on the
                // next launch instead of silently giving up.
                FirewallPrefs.ClearPrompted();
                log.Append("firewall: update failed: " + (detail.Length > 0 ? detail : "unknown error") +
                    "; the offer will be repeated on the next launch");
            }

            string message = ok
                ? "Брандмауэр: правило добавлено для частной сети"
                : "Брандмауэр: " + (detail.Length > 0 ? detail : "правило не добавлено");
            try
            {
                BeginInvoke(new Action(delegate
                {
                    ShowToast(message, ok ? Theme.Accent : Theme.Danger);
                }));
            }
            catch (InvalidOperationException error)
            {
                log.Append("firewall: result dropped, window is gone: " + Errors.Describe(error));
            }
        }

        /// <summary>
        /// One-time, installed-only offer to add the Private inbound rules. The
        /// per-user installer cannot elevate silently, so this is the explicit
        /// consent step; the existing elevated helper does the actual work.
        /// </summary>
        private void MaybePromptFirewall()
        {
            if (demo || noEngine || exePath == null || !engineOnline) return;
            if (FirewallPrefs.Prompted) return;
            if (!IsInstalledLayout()) return;

            string message = "Чтобы второй компьютер мог подключаться к этому, Windows нужно " +
                "разрешить Tandem входящие подключения в частной сети. Понадобится подтверждение " +
                "администратора. Правило для общественных сетей не добавляется.";
            bool allow = ConfirmDialog.Ask(this, "Разрешить Tandem в брандмауэре?", message,
                "Разрешить", ButtonKind.Primary);
            // The offer really was shown, so remember it to avoid nagging. A
            // cancelled elevation clears the flag again (see FixFirewall), which
            // makes the next launch offer it once more.
            FirewallPrefs.MarkPrompted();
            log.Append("firewall: first-run offer " + (allow ? "accepted" : "declined"));
            if (allow) FixFirewall();
        }

        /// <summary>True when the engine was unpacked by the installer layout, not a dev tree.</summary>
        private bool IsInstalledLayout()
        {
            if (string.IsNullOrEmpty(exePath)) return false;
            try
            {
                string bin = Path.Combine(
                    Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData),
                    "Tandem", "bin") + "\\";
                return exePath.StartsWith(bin, StringComparison.OrdinalIgnoreCase);
            }
            catch (Exception error)
            {
                log.Append("firewall: cannot classify the engine path: " + Errors.Describe(error));
                return false;
            }
        }

        /// <summary>
        /// Restarts the engine. Returns false when the restart was refused
        /// (the live engine is not ours or is still stopping), so callers that
        /// persisted a role can roll the config back.
        /// </summary>
        private bool RestartEngine()
        {
            if (demo)
            {
                demoEngine.Restart();
                ShowToast("Демо-режим: движок не перезапускается", Theme.Muted);
                return true;
            }
            if (noEngine)
            {
                ShowToast("Запуск движка отключён в этом режиме", Theme.Muted);
                return true;
            }
            if (engineStopping)
            {
                ShowToast("Дождитесь остановки движка", Theme.Muted);
                return false;
            }
            if (engineAdopted && daemon == null && engineOnline)
            {
                // The engine was not started by this window; killing a process we
                // do not own is not allowed. The explicit stop action sends the
                // control API shutdown first.
                ShowToast("Движок запущен отдельно. Сначала нажмите «Остановить движок».", Theme.Danger);
                log.Append("engine restart refused: the live engine was not started by this GUI");
                return false;
            }

            ShowToast("Перезапускаю движок…", Theme.Muted);
            engineStoppedByUser = false;
            StopDaemon();
            engineGeneration++;
            engineStarting = false;
            engineAttempts = 0;
            engineFatal = false;
            engineFailure = "";
            engineFailureDetail = "";
            engineFailureShown = "";
            engineStderrTail = "";
            engineAdopted = false;
            nextEngineAttempt = DateTime.MinValue;
            DeleteStaleControlFile(control.ReadPort());
            state = new Snapshot();
            engineOnline = false;
            engineMessage = "Запускаю движок…";
            trayError = "";
            UpdateEnginePill();
            StartDaemon();
            ApplyEmptyState();
            UpdateTrayState();
            return true;
        }

        /// <summary>
        /// Explicit "stop the engine" action. It is the only place that stops
        /// an adopted engine: exit keeps it running on purpose. The control API
        /// shutdown is tried first; a child this GUI owns is killed if the
        /// engine ignores it.
        /// </summary>
        private void StopEngineFromSettings()
        {
            if (demo)
            {
                ShowToast("Демо-режим: движок не останавливается", Theme.Muted);
                return;
            }
            if (noEngine)
            {
                ShowToast("Запуск движка отключён в этом режиме", Theme.Muted);
                return;
            }
            if (engineStopping)
            {
                ShowToast("Уже останавливаю движок", Theme.Muted);
                return;
            }
            if (!engineOnline && daemon == null)
            {
                ShowToast("Движок уже остановлен", Theme.Muted);
                return;
            }

            bool adopted = daemon == null;
            string message = "Движок завершится и удалит локальный порт управления.";
            if (state != null && state.Connected)
            {
                message += "\n\nТекущий сеанс будет разорван.";
            }
            if (adopted)
            {
                message += "\n\nДвижок запущен не из Tandem, но по этой команде будет остановлен.";
            }
            if (!ConfirmDialog.Ask(this, "Остановить движок?", message, "Остановить")) return;

            engineStopping = true;
            engineOnline = false;
            engineMessage = "Останавливаю движок…";
            int generation = ++engineGeneration;
            Process child = daemon;
            int port = control.ReadPort();
            log.Append("engine: shutdown requested by the user; adopted=" + (adopted ? "true" : "false") +
                "; pid=" + (child == null ? "-" : SafePid(child)));
            UpdateEnginePill();
            if (!state.HasData) ApplyEmptyState();
            else UpdateEngineHero();
            UpdateTrayState();

            ThreadPool.QueueUserWorkItem(delegate
            {
                ControlReply reply = control.Send("shutdown", null);
                bool stopped = false;
                DateTime deadline = DateTime.UtcNow.AddSeconds(8);
                while (DateTime.UtcNow < deadline)
                {
                    bool processGone = true;
                    if (child != null)
                    {
                        try { processGone = child.HasExited; }
                        catch (Exception error)
                        {
                            log.Append("engine: shutdown process check failed: " + Errors.Describe(error));
                            processGone = true;
                        }
                    }
                    bool portGone = port <= 0 || !control.IsPortOpen(port);
                    if (processGone && portGone)
                    {
                        stopped = true;
                        break;
                    }
                    Thread.Sleep(200);
                }

                EngineStopResult result = new EngineStopResult();
                result.Generation = generation;
                result.Stopped = stopped;
                result.Reachable = reply.Reachable;
                result.Ok = reply.Ok;
                result.Error = reply.Error;
                try
                {
                    BeginInvoke(new Action(delegate { HandleEngineStopped(result); }));
                }
                catch (Exception error)
                {
                    log.Append("engine: shutdown callback dropped: " + Errors.Describe(error));
                }
            });
        }

        /// <summary>Worker-thread result of a user-requested engine stop.</summary>
        private sealed class EngineStopResult
        {
            public int Generation;
            public bool Stopped;
            public bool Reachable;
            public bool Ok;
            public string Error = "";
        }

        private void HandleEngineStopped(EngineStopResult result)
        {
            if (result.Generation != engineGeneration) return;
            engineStopping = false;

            if (result.Stopped)
            {
                CompleteEngineStop(true);
                return;
            }

            if (daemon != null)
            {
                // Our own child ignored shutdown: the Job Object path (Kill)
                // is allowed because this window started it.
                log.Append("engine: shutdown did not stop the child; killing it");
                StopDaemon();
                CompleteEngineStop(true);
                return;
            }

            // An adopted engine is not ours to kill. It may still be alive, so
            // do not pretend the stop worked.
            engineStoppedByUser = false;
            engineOnline = true;
            engineMessage = "Движок остановлен";
            string message = result.Reachable && !result.Ok
                ? "Эта версия движка не поддерживает остановку. Завершите tandem.exe вручную."
                : "Движок не остановился за 8 секунд. Попробуйте ещё раз.";
            log.Append("engine: shutdown failed; reachable=" + (result.Reachable ? "true" : "false") +
                "; ok=" + (result.Ok ? "true" : "false") + "; error=" + result.Error);
            ShowToast(message, Theme.Danger);
            UpdateEnginePill();
            if (!state.HasData) ApplyEmptyState();
            else UpdateEngineHero();
            UpdateTrayState();
            RequestStatus();
        }

        private void CompleteEngineStop(bool viaShutdown)
        {
            StopDaemon();
            engineAdopted = false;
            engineOnline = false;
            engineStarting = false;
            engineStopping = false;
            engineStoppedByUser = true;
            engineFatal = false;
            engineAttempts = 0;
            engineFailure = "";
            engineFailureDetail = "";
            engineFailureShown = "";
            engineMessage = "Движок остановлен";
            awaiting = false;
            awaitingName = null;
            state = new Snapshot();
            DeleteStaleControlFile(control.ReadPort());
            UpdateEnginePill();
            ApplyEmptyState();
            UpdateTrayState();
            ShowToast("Движок остановлен", Theme.Muted);
            log.Append(viaShutdown
                ? "engine: stopped by the user"
                : "engine: stop requested by the user finished without shutdown");
        }

        // ------------------------------------------------------------------
        // Control API plumbing
        // ------------------------------------------------------------------

        private void RequestStatus()
        {
            if (demo || pollBusy) return;
            pollBusy = true;
            ThreadPool.QueueUserWorkItem(delegate
            {
                ControlReply reply = control.Send("status", null);
                try
                {
                    BeginInvoke(new Action(delegate
                    {
                        pollBusy = false;
                        HandleStatus(reply);
                    }));
                }
                catch (Exception error)
                {
                    pollBusy = false;
                    log.Append("status callback dropped: " + error.GetType().Name);
                }
            });
        }

        private void OnPollTick()
        {
            if (shuttingDown) return;
            if (showRequested)
            {
                showRequested = false;
                RestoreWindow(true);
            }
            if (toast != null && toast.Visible && DateTime.UtcNow > toastUntil)
            {
                toast.Visible = false;
            }
            if (awaiting && (DateTime.UtcNow - awaitingSince).TotalSeconds > 90)
            {
                string name = awaitingName;
                awaiting = false;
                awaitingName = null;
                string message = "Нет подтверждения от " + (string.IsNullOrEmpty(name) ? "второго компьютера" : name) +
                    ". Проверьте, что Tandem запущен и запрос виден на нём.";
                SetManualStatus(message, true);
                ShowToast(message, Theme.Warn);
                log.Append("connect: approval was not confirmed within 90 s");
            }
            if (demo)
            {
                demoEngine.Tick();
                ApplyState(demoEngine.Current);
                return;
            }
            // A start must never wedge the state machine: if the readiness
            // callback was lost (form busy, thread died), clear the flag.
            if (engineStarting && (DateTime.UtcNow - engineStartingSince).TotalSeconds > 15)
            {
                engineStarting = false;
                log.Append("engine: readiness watchdog cleared a stuck start flag");
                ScheduleEngineRetry();
                UpdateEnginePill();
                if (!state.HasData) ApplyEmptyState();
            }
            RequestStatus();
        }

        private void OnAnimTick()
        {
            searchPhase = (searchPhase + 1) % 4;
            if (activeScreen == 1 && devicesBody != null)
            {
                Control[] labels = devicesBody.Controls.Find("searchLabel", true);
                foreach (Control label in labels)
                {
                    label.Text = AnimationDots("Поиск компьютеров в сети");
                }
            }
            if (demo)
            {
                // Keep the hero session clock moving between polls, but never
                // show a session timer after a clean disconnect.
                if (homeMetaRight != null)
                {
                    homeMetaRight.Text = state.Connected && state.StartedAtMs > 0
                        ? "Сеанс " + Fmt.Session(state.StartedAtMs)
                        : "";
                }
            }
        }

        private void HandleStatus(ControlReply reply)
        {
            if (!reply.Reachable || !reply.Ok)
            {
                // "Reachable" only proves that something holds the port. An answer
                // without ok (unauthorized, invalid request) is another process or
                // another install, never our engine: do not adopt it and do not
                // send it shutdown.
                if (reply.Reachable && engineFailure.Length == 0)
                {
                    log.Append("engine: status answered without ok; treating it as a foreign process");
                }
                engineOnline = false;
                engineSilentPolls++;
                if (EngineHasExited())
                {
                    engineSilentPolls = 0;
                    HandleEngineExit();
                }
                else if (daemon != null && !engineStarting && !state.Connected && engineSilentPolls >= 20)
                {
                    // A live child that ignores its local API for ~20 s is wedged.
                    // Never do this during a session: losing the session is worse
                    // than a stale status.
                    engineSilentPolls = 0;
                    log.Append("engine: control API silent for 20 s; restarting the child");
                    FailEngine("api_silent", "Движок не отвечает",
                        "Локальный API не отвечал 20 секунд. Перезапускаю движок.", false);
                    StopDaemon();
                    ScheduleEngineRetry();
                }
                else if (daemon == null)
                {
                    engineSilentPolls = 0;
                }

                // The reason must survive every poll: only a successful status
                // clears engineFailure (see the reachable branch below).
                if (engineStopping) engineMessage = "Останавливаю движок…";
                else if (engineStoppedByUser) engineMessage = "Движок остановлен";
                else if (engineStarting) engineMessage = "Запускаю движок…";
                else if (engineFailure.Length == 0) engineMessage = "Движок остановлен";
                UpdateEnginePill();
                if (!state.HasData)
                {
                    ApplyEmptyState();
                }
                else
                {
                    UpdateEngineHero();
                }
                UpdateTrayState();
                if (!noEngine && !engineFatal && !engineStarting && !engineStopping && !engineStoppedByUser &&
                    daemon == null && DateTime.UtcNow >= nextEngineAttempt)
                {
                    StartDaemon();
                }
                return;
            }

            DropDeadEngine();
            engineOnline = true;
            engineSilentPolls = 0;
            engineAdopted = daemon == null;
            engineStarting = false;
            engineAttempts = 0;
            if (!engineStopping) engineStoppedByUser = false;
            ClearEngineFailure();
            engineMessage = "Движок работает";
            UpdateEnginePill();
            if (!firewallPromptChecked)
            {
                firewallPromptChecked = true;
                BeginInvoke(new Action(delegate
                {
                    if (!IsDisposed) MaybePromptFirewall();
                }));
            }

            Snapshot snapshot = SnapshotParser.Parse(reply.Data);
            if (snapshot == null) return;
            if (snapshot.Role == "primary" || snapshot.Role == "secondary") role = snapshot.Role;
            ApplyState(snapshot);
        }

        /// <summary>
        /// True when this window's child process is gone. A process handle that
        /// cannot answer is treated as exited: the retry path is safer than a
        /// state that never changes.
        /// </summary>
        private bool EngineHasExited()
        {
            Process child = daemon;
            if (child == null) return false;
            try
            {
                return child.HasExited;
            }
            catch (Exception error)
            {
                log.Append("engine: process state unavailable: " + Errors.Describe(error));
                return true;
            }
        }

        /// <summary>
        /// Hero text while the control API is away: the last failure wins over
        /// the generic "starting" line.
        /// </summary>
        private void UpdateEngineHero()
        {
            if (homeStatus == null) return;
            if (engineFailure.Length > 0)
            {
                homeStatus.Text = engineFailure;
                homeStatus.ForeColor = Theme.HeroDanger;
                homeDot.DotColor = Theme.HeroDanger;
                homePeer.Text = engineFailureDetail.Length > 0 ? engineFailureDetail : "Откройте журнал в «Настройках».";
            }
            else
            {
                if (engineStopping)
                {
                    homeStatus.Text = "Останавливаю движок…";
                    homeStatus.ForeColor = Theme.HeroMuted;
                    homeDot.DotColor = Theme.HeroMuted;
                    homePeer.Text = "Ждём, пока движок закроется";
                }
                else if (engineStoppedByUser)
                {
                    homeStatus.Text = "Движок остановлен";
                    homeStatus.ForeColor = Theme.HeroWarn;
                    homeDot.DotColor = Theme.HeroWarn;
                    homePeer.Text = "Нажмите «Запустить движок», чтобы снова включить";
                }
                else
                {
                    homeStatus.Text = engineStarting ? "Запускаю движок…" : "Движок остановлен";
                    homeStatus.ForeColor = engineStarting ? Theme.HeroMuted : Theme.HeroWarn;
                    homeDot.DotColor = engineStarting ? Theme.HeroMuted : Theme.HeroWarn;
                    homePeer.Text = engineStarting
                        ? "Это займёт пару секунд"
                        : "Повторяю попытку подключиться к локальному API";
                }
            }
            homePeer.ForeColor = Theme.HeroMuted;
            if (engineStoppedByUser)
            {
                SetHomeAction("Запустить движок", ButtonKind.Primary, true);
            }
            else if (engineFatal)
            {
                SetHomeAction("Перезапустить движок", ButtonKind.Primary, true);
            }
        }

        private void RunCommand(string command, Dictionary<string, object> args, CommandCallback callback)
        {
            if (demo)
            {
                ControlReply reply = demoEngine.Command(command, args);
                if (command == "approve" || command == "deny" || command == "forget" ||
                    command == "connect" || command == "disconnect")
                {
                    ApplyState(demoEngine.Current);
                }
                if (callback != null) callback(reply);
                return;
            }
            if (commandBusy)
            {
                ShowToast("Дождитесь завершения предыдущего действия", Theme.Muted);
                return;
            }
            commandBusy = true;
            ThreadPool.QueueUserWorkItem(delegate
            {
                ControlReply reply = control.Send(command, args);
                try
                {
                    BeginInvoke(new Action(delegate
                    {
                        commandBusy = false;
                        if (!reply.Reachable)
                        {
                            engineOnline = false;
                            if (engineFailure.Length == 0) engineMessage = "Запускаю движок…";
                            UpdateEnginePill();
                            if (engineFailure.Length == 0 && !engineStarting && !engineFatal &&
                                !engineStopping && !engineStoppedByUser)
                            {
                                nextEngineAttempt = DateTime.MinValue;
                                StartDaemon();
                            }
                            ShowToast(engineStopping || engineStoppedByUser
                                ? "Движок остановлен"
                                : (engineFailure.Length > 0
                                    ? engineFailure
                                    : "Движок не отвечает. Пробую перезапустить."), Theme.Danger);
                            if (callback != null) callback(reply);
                            return;
                        }
                        if (callback != null) callback(reply);
                        RequestStatus();
                    }));
                }
                catch (Exception error)
                {
                    commandBusy = false;
                    log.Append("control: " + command + " callback dropped: " + Errors.Describe(error));
                }
            });
        }

        // ------------------------------------------------------------------
        // State rendering
        // ------------------------------------------------------------------

        private void ApplyEmptyState()
        {
            if (state.HasData) return;
            ApplyRoleSelection();
            string name = demo ? "DESKTOP-A" : Environment.MachineName;
            homeDevice.Text = string.IsNullOrEmpty(name) ? "Этот компьютер" : name;
            if (engineFailure.Length > 0)
            {
                // The real reason, not the generic "starting" line: it is the
                // only thing the user can act on while there is no engine.
                homeStatus.Text = engineFailure;
                homeStatus.ForeColor = Theme.HeroDanger;
                homeDot.DotColor = Theme.HeroDanger;
                homePeer.Text = engineFailureDetail.Length > 0
                    ? engineFailureDetail
                    : "Откройте журнал в «Настройках».";
                homePeer.ForeColor = Theme.HeroMuted;
            }
            else
            {
                if (engineStopping)
                {
                    homeStatus.Text = "Останавливаю движок…";
                    homeStatus.ForeColor = Theme.HeroMuted;
                    homeDot.DotColor = Theme.HeroMuted;
                    homePeer.Text = "Ждём, пока движок закроется";
                }
                else if (engineStoppedByUser)
                {
                    homeStatus.Text = "Движок остановлен";
                    homeStatus.ForeColor = Theme.HeroWarn;
                    homeDot.DotColor = Theme.HeroWarn;
                    homePeer.Text = "Нажмите «Запустить движок», чтобы снова включить";
                }
                else
                {
                    homeStatus.Text = engineStarting ? "Запускаю движок…" : "Движок остановлен";
                    homeStatus.ForeColor = engineStarting ? Theme.HeroText : Theme.HeroWarn;
                    homeDot.DotColor = engineStarting ? Theme.HeroMuted : Theme.HeroWarn;
                    homePeer.Text = engineStarting ? "Это займёт пару секунд" : "Повторяю попытку подключиться к локальному API";
                }
                homePeer.ForeColor = Theme.HeroMuted;
            }
            SetHomeAction(
                engineStoppedByUser ? "Запустить движок"
                    : (engineFatal ? "Перезапустить движок" : (role == "secondary" ? "Выбрать компьютер" : "Показать код")),
                ButtonKind.Primary,
                engineStoppedByUser || engineFatal);
            homeMetaLeft.Text = "Определяю экраны…";
            homeMetaRight.Text = "";
            statRtt.Value = "—";
            statRtt.UnitText = "";
            statRtt.ValueColor = Theme.Muted;
            statRtt.Caption = "RTT до второго ПК";
            statClipboard.Value = "0";
            statClipboard.Caption = "Событий за сеанс";
            statTransfers.Value = "0";
            statTransfers.Caption = "Нет активных передач";
            state.Pending = null;
            RelayoutHome();
            UpdateTransfers();

            string emptySignature = "empty|" + (engineOnline ? "1" : "0") + "|" + role + "|" +
                engineFailure + (engineFatal ? "|fatal" : "") + (engineStoppedByUser ? "|stopped" : "") +
                (demo ? "|demo" : "");
            if (emptySignature != devicesSignature)
            {
                devicesSignature = emptySignature;
                RebuildDevices();
            }
            UpdateTrayState();
        }

        private void ApplyState(Snapshot snapshot)
        {
            if (snapshot == null) return;
            state = snapshot;
            if (rolePersistPending) PersistCommandLineRole();
            if (!snapshot.Connected)
            {
                string stale = snapshot.Status == null ? "" : snapshot.Status;
                if (stale.StartsWith("connected to ", StringComparison.OrdinalIgnoreCase) ||
                    stale.StartsWith("подключено к ", StringComparison.OrdinalIgnoreCase))
                {
                    snapshot.Status = "не подключено";
                }
            }
            if (!string.IsNullOrEmpty(snapshot.Role)) role = snapshot.Role;
            ApplyRoleSelection();
            UpdateLayoutAvailability();
            if (awaiting && snapshot.Connected)
            {
                awaiting = false;
                awaitingName = null;
            }
            if (awaiting && !snapshot.Connected)
            {
                // The connect command can succeed while the actual attempt fails
                // later (TCP refused, pairing_denied) and is reported only through
                // LastError. Hiding it until the 90 s timeout makes the failure
                // invisible, so any new non-empty error ends the wait.
                string engineError = snapshot.LastError == null ? "" : snapshot.LastError;
                if (engineError.Length > 0 &&
                    !string.Equals(engineError, awaitingStartError, StringComparison.Ordinal))
                {
                    awaiting = false;
                    awaitingName = null;
                    string message = Fmt.Error(engineError);
                    SetManualStatus("Не удалось подключиться: " + message, true);
                    ShowToast(message, Theme.Danger);
                    log.Append("connect: wait ended by a new engine error");
                }
            }
            if (awaiting && snapshot.Pending != null && role == "primary")
            {
                awaiting = false;
                awaitingName = null;
            }
            if (snapshot.Connected && manualStatus != null)
            {
                string peerName = snapshot.Peer != null && !string.IsNullOrEmpty(snapshot.Peer.Name)
                    ? snapshot.Peer.Name
                    : "второму компьютеру";
                SetManualStatus("Подключено к " + peerName, false);
            }

            string deviceName = snapshot.DeviceName;
            if (string.IsNullOrEmpty(deviceName)) deviceName = Environment.MachineName;
            homeDevice.Text = string.IsNullOrEmpty(deviceName) ? "Этот компьютер" : deviceName;

            bool pendingNow = snapshot.Pending != null;
            if (awaiting && !snapshot.Connected)
            {
                homeStatus.Text = "Ожидаем подтверждения";
                homeStatus.ForeColor = Theme.HeroWarn;
                homeDot.DotColor = Theme.HeroWarn;
                homePeer.Text = "Подтвердите подключение на " + (string.IsNullOrEmpty(awaitingName) ? "втором компьютере" : awaitingName);
            }
            else
            {
                homeStatus.Text = Fmt.Status(snapshot.Status, snapshot);
                homeDot.DotColor = snapshot.Connected ? Theme.HeroAccent : (snapshot.LastError != null ? Theme.HeroDanger : Theme.HeroMuted);
                homeStatus.ForeColor = snapshot.Connected ? Theme.HeroText : Theme.HeroMuted;
                homePeer.Text = Fmt.PeerLine(snapshot, awaiting);
            }
            if (snapshot.LastError != null && !snapshot.Connected && !awaiting)
            {
                homePeer.Text = "Последняя ошибка: " + Fmt.Error(snapshot.LastError);
            }
            homePeer.ForeColor = snapshot.LastError != null && !snapshot.Connected ? Theme.HeroWarn : Theme.HeroMuted;

            if (snapshot.Connected)
            {
                SetHomeAction("Отключить", ButtonKind.OnInk, true);
            }
            else if (awaiting)
            {
                SetHomeAction("Ожидаем…", ButtonKind.OnInk, false);
            }
            else if (pendingNow)
            {
                SetHomeAction(role == "secondary" ? "Выбрать компьютер" : "Показать код", ButtonKind.OnInk, true);
            }
            else if (role == "secondary")
            {
                bool hasTarget = BestConnectTarget() != null;
                SetHomeAction(hasTarget ? "Подключить" : "Выбрать компьютер", ButtonKind.Primary, true);
            }
            else
            {
                SetHomeAction("Показать код", ButtonKind.Primary, true);
            }

            string monitors = snapshot.Monitors > 0
                ? snapshot.Monitors + (snapshot.Monitors == 1 ? " монитор" : (snapshot.Monitors < 5 ? " монитора" : " мониторов"))
                : "";
            string desktop = string.IsNullOrEmpty(snapshot.Desktop) ? "" : " · " + snapshot.Desktop;
            homeMetaLeft.Text = monitors.Length == 0 ? "Экраны не определены" : monitors + desktop;
            homeMetaRight.Text = snapshot.Connected && snapshot.StartedAtMs > 0 ? "Сеанс " + Fmt.Session(snapshot.StartedAtMs) : "";

            if (snapshot.Connected && snapshot.RttMs.HasValue)
            {
                statRtt.Value = snapshot.RttMs.Value.ToString();
                statRtt.UnitText = "мс";
                statRtt.ValueColor = Theme.Ink;
                statRtt.Caption = "RTT до второго ПК";
            }
            else
            {
                statRtt.Value = "—";
                statRtt.UnitText = "";
                statRtt.ValueColor = Theme.Muted;
                statRtt.Caption = "RTT до второго ПК";
            }
            statClipboard.Value = snapshot.ClipboardEvents.ToString();
            statClipboard.Caption = "Событий за сеанс";
            int totalTransfers = snapshot.Transfers.Count;
            int activeTransfers = 0;
            foreach (TransferRecord transfer in snapshot.Transfers)
            {
                if (transfer.Status == "active" || transfer.Status == "pending") activeTransfers++;
            }
            statTransfers.Value = totalTransfers.ToString();
            statTransfers.Caption = activeTransfers == 0 ? "Нет активных передач" : HumanTransfers(activeTransfers) + " в работе";

            if (snapshot.PairingCode != null) code = snapshot.PairingCode;
            codeSeconds = (int)snapshot.PairingSecondsLeft;
            if (role == "primary")
            {
                codeCaption.Text = "Код сопряжения";
                codeButton.Visible = true;
                codeButton.Text = codeVisible ? "Скрыть код" : "Показать код";
                codeMore.Left = codeCard.Width - S(24) - codeMore.Width;
                codeMore.Text = moreOpen ? "Свернуть" : "Дополнительно";
                if (codeVisible)
                {
                    codeSub.Font = Theme.MonoCode;
                    codeSub.ForeColor = Theme.Accent;
                    codeSub.Top = S(162);
                    codeSub.Height = S(20);
                    codeSub.Text = string.IsNullOrEmpty(code) ? "—" : code +
                        (codeSeconds > 0 ? "   ·   " + (codeSeconds / 60) + ":" + (codeSeconds % 60).ToString("00") : "");
                }
                else
                {
                    codeSub.Font = Theme.Small;
                    codeSub.ForeColor = Theme.Muted;
                    codeSub.Top = S(162);
                    codeSub.Height = S(16);
                    codeSub.Text = "Резервный способ подключения";
                }
                if (primaryCodeLabel != null) primaryCodeLabel.Text = string.IsNullOrEmpty(code) ? "—" : code;
            }
            else
            {
                codeCaption.Text = "Ручное подключение";
                codeButton.Visible = false;
                codeMore.Left = codeCard.Width - S(24) - codeMore.Width;
                codeMore.Text = moreOpen ? "Свернуть" : "Дополнительно";
                codeSub.Font = Theme.Small;
                codeSub.ForeColor = Theme.Muted;
                codeSub.Top = S(162);
                codeSub.Height = S(16);
                codeSub.Text = "Введите адрес главного ПК. Код не обязателен";
            }

            if (moreOpen)
            {
                SetMoreControlsVisible(primaryMore, role == "primary");
                SetMoreControlsVisible(secondaryMore, role != "primary");
            }

            if (pendingNow)
            {
                pendingTitle.Text = snapshot.Pending.Name + " хочет подключиться";
                string where = string.IsNullOrEmpty(snapshot.Pending.Addr) ? "" : snapshot.Pending.Addr;
                string fingerprint = snapshot.Pending.Fingerprint;
                long age = snapshot.Pending.RequestedAtMs > 0
                    ? Math.Max(0, (Fmt.NowMs() - snapshot.Pending.RequestedAtMs) / 1000)
                    : 0;
                string ageText = age < 5 ? "только что" : (age < 60 ? age + " с назад" : (age / 60) + " мин назад");
                string sub = where.Length > 0 ? where + " · запрос " + ageText : "Запрос " + ageText;
                pendingSub.Text = sub;
                pendingFingerprint.Text = string.IsNullOrEmpty(fingerprint) ? "Отпечаток недоступен" : fingerprint;
            }

            ApplyLayoutSelection(SideIndex(snapshot.LayoutSide));
            UpdateDropVisual();
            UpdateTransfers();
            RelayoutHome();
            UpdatePendingButtons();

            string signature = BuildDevicesSignature();
            if (signature != devicesSignature)
            {
                devicesSignature = signature;
                RebuildDevices();
            }

            diagInfo.Text = "Порт управления: " + (control != null && control.LastPort > 0 ? control.LastPort.ToString() : "—");
            sidebarVersion.Text = AppVersionText();

            if (snapshot.LastError != null && !snapshot.Connected) trayError = Fmt.Error(snapshot.LastError);
            else if (snapshot.Connected || engineOnline) trayError = "";
            UpdateTrayState();

            if (!demo && !didInitialJump && role == "secondary" && !snapshot.Connected &&
                snapshot.Trusted.Count == 0 && snapshot.Discovered.Count == 0 && activeScreen == 0)
            {
                didInitialJump = true;
                ShowScreen(1);
            }
        }

        private void UpdatePendingButtons()
        {
            bool pending = state.Pending != null;
            pendingApprove.Enabled = pending && !commandBusy;
            pendingDeny.Enabled = pending && !commandBusy;
        }

        private string BuildDevicesSignature()
        {
            StringBuilder text = new StringBuilder();
            text.Append(role).Append('|');
            text.Append(state.Peer == null ? "" : state.Peer.DeviceId).Append('|');
            text.Append(state.Pending == null ? "" : state.Pending.DeviceId).Append('|');
            text.Append(awaiting ? awaitingName : "").Append('|');
            text.Append(engineOnline ? "1" : "0").Append('|');
            text.Append(engineFailure).Append('|').Append(engineFatal ? "1" : "0").Append('|');
            foreach (PeerRecord peer in state.Discovered)
            {
                text.Append(peer.DeviceId).Append(peer.Name).Append(peer.Host).Append(peer.Port)
                    .Append(peer.Trusted ? "T" : "F").Append(peer.Connected ? "C" : "F")
                    .Append(peer.PairingOpen ? "P" : "F").Append(';');
            }
            text.Append('#');
            foreach (PeerRecord peer in state.Trusted)
            {
                text.Append(peer.DeviceId).Append(peer.Name).Append(peer.Host).Append(peer.Port)
                    .Append(peer.Connected ? "C" : "F").Append(';');
            }
            return text.ToString();
        }

        // ------------------------------------------------------------------
        // Engine process
        // ------------------------------------------------------------------

        /// <summary>
        /// Ensures exactly one engine is running. A live control API on
        /// control.port is adopted instead of spawning a second process (that is
        /// how an engine left by a previous launch is reused). Otherwise the
        /// child is started, put in a kill-on-close job object, and only counted
        /// as started when its control API answers.
        /// </summary>
        private void StartDaemon()
        {
            if (demo || noEngine || shuttingDown) return;
            if (engineStarting || engineFatal) return;
            if (engineStopping || engineStoppedByUser) return;
            if (daemon != null && !EngineHasExited()) return;
            if (DateTime.UtcNow < nextEngineAttempt) return;
            if (string.IsNullOrEmpty(exePath) || !File.Exists(exePath))
            {
                if (engineResolveError.Length > 0)
                {
                    FailEngine("engine_untrusted", "Движок не прошёл проверку", engineResolveError, true);
                }
                else
                {
                    FailEngine("exe_missing", "Не найден tandem.exe",
                        "tandem.exe не найден: " + (exePath == null ? "(null)" : exePath) +
                        ". Переустановите Tandem.", true);
                }
                return;
            }

            engineStarting = true;
            engineStartingSince = DateTime.UtcNow;
            int generation = ++engineGeneration;
            int port = control.ReadPort();
            ThreadPool.QueueUserWorkItem(delegate
            {
                bool live = false;
                bool busy = false;
                if (port > 0)
                {
                    ControlReply probe = control.Send("status", null);
                    // Reachability alone is not ownership: any process holding the
                    // port accepts the TCP connection. Only a well-formed answer to
                    // status proves a compatible Tandem control API.
                    live = probe.Reachable && probe.Ok;
                    if (probe.Reachable && !probe.Ok)
                    {
                        log.Append("engine: control port answered without ok; " +
                            "treating it as a foreign process");
                    }
                    if (!live) busy = control.IsPortOpen(port);
                }
                try
                {
                    BeginInvoke(new Action(delegate
                    {
                        if (shuttingDown || generation != engineGeneration) return;
                        if (live)
                        {
                            AttachToEngine();
                            return;
                        }
                        if (busy)
                        {
                            // Something holds the recorded control port. Do not
                            // delete its file and do not start a second engine.
                            engineStarting = false;
                            engineAttempts++;
                            FailEngine("control_port_busy", "Порт управления занят посторонним процессом",
                                "Порт " + port + " занят другим процессом. Закройте его и перезапустите движок.",
                                false);
                            ScheduleEngineRetry();
                            return;
                        }
                        if (port > 0) DeleteStaleControlFile(port);
                        SpawnEngine(generation);
                    }));
                }
                catch (Exception error)
                {
                    log.Append("engine: probe callback dropped: " + Errors.Describe(error));
                }
            });
        }

        /// <summary>Reuses the engine that is already listening instead of spawning one.</summary>
        private void AttachToEngine()
        {
            engineStarting = false;
            engineAdopted = true;
            engineAttempts = 0;
            engineSilentPolls = 0;
            engineFatal = false;
            if (!engineStopping) engineStoppedByUser = false;
            ClearEngineFailure();
            engineOnline = true;
            engineMessage = "Движок работает";
            log.Append("engine: attached to a live control API on port " + control.LastPort);
            UpdateEnginePill();
            UpdateTrayState();
            RequestStatus();
        }

        /// <summary>
        /// Command line for the child. --config is global in the CLI and pins
        /// the exact file the GUI edits; TANDEM_DATA_DIR (set separately) pins
        /// identity, logs and transfers to the same root.
        /// </summary>
        private string BuildEngineArguments()
        {
            string configPath = Path.Combine(dataDir, "config.toml");
            StringBuilder args = new StringBuilder();
            args.Append("--config \"").Append(configPath).Append("\" ");
            args.Append(role == "secondary" ? "connect" : "serve");
            return args.ToString();
        }

        private void SpawnEngine(int generation)
        {
            if (shuttingDown || generation != engineGeneration) return;
            try
            {
                ProcessStartInfo info = new ProcessStartInfo();
                info.FileName = exePath;
                // The engine resolves its data directory from TANDEM_DATA_DIR;
                // without it a GUI started with --data-dir would talk to a
                // different config/identity than the one it reads itself.
                info.Arguments = BuildEngineArguments();
                info.WorkingDirectory = appDir;
                info.UseShellExecute = false;
                info.CreateNoWindow = true;
                info.RedirectStandardOutput = true;
                info.RedirectStandardError = true;
                info.StandardOutputEncoding = Encoding.UTF8;
                info.StandardErrorEncoding = Encoding.UTF8;
                try
                {
                    info.EnvironmentVariables["TANDEM_DATA_DIR"] = dataDir;
                }
                catch (Exception error)
                {
                    log.Append("engine: cannot set TANDEM_DATA_DIR: " + Errors.Describe(error));
                }

                Process child = new Process();
                child.StartInfo = info;
                child.OutputDataReceived += delegate(object sender, DataReceivedEventArgs e)
                {
                    if (e.Data != null) log.Append(e.Data);
                };
                child.ErrorDataReceived += delegate(object sender, DataReceivedEventArgs e)
                {
                    if (e.Data == null) return;
                    log.Append(e.Data);
                    if (e.Data.Trim().Length > 0) AppendStderr(e.Data);
                };
                child.Start();
                daemon = child;
                engineAdopted = false;
                engineSilentPolls = 0;
                engineStderrTail = "";
                engineAttempts++;
                // The job is the only thing that survives a hard kill of the GUI;
                // it also covers the child's future children.
                EngineJob job = EnsureEngineJob();
                if (job != null) job.Attach(child);
                child.BeginOutputReadLine();
                child.BeginErrorReadLine();
                engineMessage = "Запускаю движок…";
                UpdateEnginePill();
                log.Append("engine: started pid " + SafePid(child) + ", attempt " + engineAttempts +
                    " of " + EngineMaxAttempts);
                WaitForEngineReady(child, generation);
            }
            catch (Exception error)
            {
                engineStarting = false;
                FailEngine("spawn_failed", "Не удалось запустить движок",
                    "Не удалось запустить " + exePath + ": " + error.Message, true);
            }
        }

        /// <summary>
        /// Pings control.port until it answers or the process dies. Runs on a
        /// worker thread; a spawn alone is not success.
        /// </summary>
        private void WaitForEngineReady(Process child, int generation)
        {
            ThreadPool.QueueUserWorkItem(delegate
            {
                DateTime deadline = DateTime.UtcNow.AddMilliseconds(EngineReadyTimeoutMs);
                bool ready = false;
                bool exited = false;
                while (DateTime.UtcNow < deadline)
                {
                    bool alive;
                    try
                    {
                        alive = !child.HasExited;
                    }
                    catch (Exception error)
                    {
                        log.Append("engine: readiness check failed: " + Errors.Describe(error));
                        alive = false;
                    }
                    if (!alive)
                    {
                        exited = true;
                        break;
                    }
                    ControlReply ping = control.Send("ping", null);
                    if (ping.Reachable && ping.Ok)
                    {
                        ready = true;
                        break;
                    }
                    Thread.Sleep(EngineReadyStepMs);
                }

                EngineReadyResult result = new EngineReadyResult();
                result.Generation = generation;
                result.Ready = ready;
                result.Exited = exited;
                try
                {
                    BeginInvoke(new Action(delegate { HandleEngineReady(result); }));
                }
                catch (Exception error)
                {
                    log.Append("engine: readiness callback dropped: " + Errors.Describe(error));
                }
            });
        }

        private void HandleEngineReady(EngineReadyResult result)
        {
            if (shuttingDown || result.Generation != engineGeneration) return;
            engineStarting = false;
            if (result.Ready)
            {
                engineAttempts = 0;
                engineFatal = false;
                ClearEngineFailure();
                engineOnline = true;
                engineMessage = "Движок работает";
                log.Append("engine: control API answered on port " + control.LastPort);
                UpdateEnginePill();
                UpdateTrayState();
                RequestStatus();
                return;
            }
            if (result.Exited)
            {
                HandleEngineExit();
                return;
            }

            // Still running but silent: kill it so the retry can bind the ports.
            FailEngine("api_silent", "Движок не отвечает",
                "Движок не ответил на ping за " + (EngineReadyTimeoutMs / 1000) + " с. " +
                "Последняя строка stderr: " + DescribeStderr(), false);
            StopDaemon();
            ScheduleEngineRetry();
        }

        /// <summary>
        /// Records why the child ended, then either adopts a live engine (when the
        /// cause is a taken port that answers on control.port) or schedules a
        /// restart with backoff.
        /// </summary>
        private void HandleEngineExit()
        {
            // The poll and the readiness callback can both observe the same exit;
            // only the first one owns the failure text and the retry schedule.
            if (daemon == null && engineFailure.Length > 0) return;
            int exitCode = -1;
            Process child = daemon;
            if (child != null)
            {
                try { exitCode = child.ExitCode; }
                catch (Exception error) { log.Append("engine: exit code unavailable: " + Errors.Describe(error)); }
            }
            string tail = DescribeStderr();
            StopDaemon();
            engineStarting = false;
            engineOnline = false;

            string reason = ExplainEngineFailure(exitCode, tail);
            string detail = "tandem.exe завершился с кодом " + exitCode +
                (tail.Length == 0 ? "" : " · stderr: " + tail);
            log.Append("engine: exit code " + exitCode + (tail.Length == 0 ? "" : " · stderr: " + tail));
            FailEngine("engine_exit", reason, detail, false);

            if (IsPortConflict(tail))
            {
                TryAdoptAfterConflict();
                return;
            }
            ScheduleEngineRetry();
        }

        /// <summary>
        /// A bind failure can mean our own older engine still listens. Check the
        /// control API once before retrying; if it answers, adopt it.
        /// </summary>
        private void TryAdoptAfterConflict()
        {
            int generation = engineGeneration;
            ThreadPool.QueueUserWorkItem(delegate
            {
                ControlReply probe = control.Send("status", null);
                try
                {
                    BeginInvoke(new Action(delegate
                    {
                        if (shuttingDown || generation != engineGeneration) return;
                        if (probe.Reachable && probe.Ok)
                        {
                            AttachToEngine();
                            return;
                        }
                        if (probe.Reachable && !probe.Ok)
                        {
                            log.Append("engine: conflict probe answered without ok; " +
                                "not adopting it");
                        }
                        ScheduleEngineRetry();
                    }));
                }
                catch (Exception error)
                {
                    log.Append("engine: adopt probe dropped: " + Errors.Describe(error));
                }
            });
        }

        private void ScheduleEngineRetry()
        {
            if (engineFatal || noEngine || shuttingDown) return;
            if (engineAttempts >= EngineMaxAttempts)
            {
                engineFatal = true;
                engineMessage = "Движок не запускается";
                log.Append("engine: giving up after " + engineAttempts + " attempts; waiting for the user");
                UpdateEnginePill();
                if (!state.HasData) ApplyEmptyState();
                else UpdateEngineHero();
                return;
            }
            int index = engineAttempts <= 0 ? 0 : engineAttempts - 1;
            if (index >= EngineRetryDelays.Length) index = EngineRetryDelays.Length - 1;
            int seconds = EngineRetryDelays[index];
            nextEngineAttempt = DateTime.UtcNow.AddSeconds(seconds);
            log.Append("engine: retry " + (engineAttempts + 1) + " of " + EngineMaxAttempts +
                " in " + seconds + " s");
        }

        /// <summary>
        /// Stores the failure so every surface shows the same reason. The toast is
        /// shown only when the text changes: the poll ticks every 700 ms.
        /// </summary>
        private void FailEngine(string code, string reason, string detail, bool fatal)
        {
            engineOnline = false;
            engineFailure = reason == null ? "" : reason;
            engineFailureDetail = detail == null ? "" : detail;
            if (fatal) engineFatal = true;
            engineMessage = engineFailure.Length > 0 ? engineFailure : "Движок остановлен";
            // English and greppable: the UI text is Russian, the log is not.
            log.Append("engine failure: code=" + code + ", fatal=" + (fatal ? "true" : "false"));
            if (engineFailure != engineFailureShown)
            {
                engineFailureShown = engineFailure;
                // Keep the toast to one line: the actionable detail lives in the
                // hero and the diagnostics log.
                ShowToast(engineFailure, Theme.Danger);
            }
            trayError = engineFailureDetail.Length > 0 ? engineFailureDetail : engineFailure;
            UpdateEnginePill();
            if (!state.HasData) ApplyEmptyState();
            else UpdateEngineHero();
            UpdateTrayState();
        }

        private void ClearEngineFailure()
        {
            engineFailure = "";
            engineFailureDetail = "";
            engineFailureShown = "";
            engineFatal = false;
            if (trayError.Length > 0) trayError = "";
        }

        /// <summary>Translates the engine's last stderr line into something a user can act on.</summary>
        private static string ExplainEngineFailure(int exitCode, string tail)
        {
            string text = tail == null ? "" : tail.ToLowerInvariant();
            if (IsPortConflict(text)) return "Порт 24800 занят";
            if (text.Contains("cannot start windows input backend")) return "Нет доступа к вводу";
            if (text.Contains("access is denied") || text.Contains("permission denied")) return "Нет прав на ввод";
            if (exitCode == -1073741515) return "Не хватает системной библиотеки";
            if (exitCode == -1073741819) return "Движок упал";
            return "Движок не запустился";
        }

        private static bool IsPortConflict(string tail)
        {
            if (string.IsNullOrEmpty(tail)) return false;
            string text = tail.ToLowerInvariant();
            return text.Contains("cannot bind") ||
                text.Contains("cannot listen") ||
                text.Contains("address already in use") ||
                text.Contains("os error 10048") ||
                text.Contains("10048");
        }

        /// <summary>
        /// Keeps the last few stderr lines: "cannot listen on 0.0.0.0:24800" and
        /// "os error 10048" arrive on different lines, and both are needed to
        /// recognise a taken port.
        /// </summary>
        private void AppendStderr(string line)
        {
            string trimmed = line.Trim();
            if (trimmed.Length == 0) return;
            if (string.Equals(trimmed, "Caused by:", StringComparison.OrdinalIgnoreCase)) return;
            if (trimmed.StartsWith("Error:", StringComparison.OrdinalIgnoreCase))
            {
                trimmed = trimmed.Substring("Error:".Length).Trim();
            }
            if (trimmed.Length == 0) return;
            string current = engineStderrTail;
            string combined = current.Length == 0 ? trimmed : current + " · " + trimmed;
            if (combined.Length > 400) combined = combined.Substring(combined.Length - 400);
            engineStderrTail = combined;
        }

        private string DescribeStderr()
        {
            string tail = engineStderrTail;
            if (string.IsNullOrEmpty(tail)) return "";
            tail = Ansi.Clean(tail);
            // Keep the end: the OS error code is the last and most specific part.
            if (tail.Length > 180) tail = "…" + tail.Substring(tail.Length - 179);
            return tail;
        }

        private EngineJob EnsureEngineJob()
        {
            if (engineJob == null) engineJob = new EngineJob(log);
            return engineJob;
        }

        private void DisposeEngineJob()
        {
            EngineJob job = engineJob;
            engineJob = null;
            if (job == null) return;
            job.Dispose();
        }

        /// <summary>
        /// Deletes a control.port that cannot belong to a live engine. Callers
        /// must have established that nothing listens on the recorded port.
        /// </summary>
        private void DeleteStaleControlFile(int port)
        {
            if (port > 0 && control.IsPortOpen(port)) return;
            try
            {
                string path = Path.Combine(dataDir, "control.port");
                if (!File.Exists(path)) return;
                File.Delete(path);
                log.Append("engine: removed stale control.port (nothing listens on port " + port + ")");
            }
            catch (Exception error)
            {
                log.Append("engine: could not remove stale control.port: " + Errors.Describe(error));
            }
        }

        /// <summary>
        /// Another engine answered while our child is gone. Our child's exit code
        /// is not interesting any more, so just drop the handle.
        /// </summary>
        private void DropDeadEngine()
        {
            Process child = daemon;
            if (child == null) return;
            if (!EngineHasExited()) return;
            daemon = null;
            int code = -1;
            try { code = child.ExitCode; }
            catch (Exception error) { log.Append("engine: exit code unavailable: " + Errors.Describe(error)); }
            try { child.Dispose(); }
            catch (Exception error) { log.Append("engine: dispose failed: " + Errors.Describe(error)); }
            log.Append("engine: child exited with code " + code + " while the control API is alive");
        }

        private static string SafePid(Process process)
        {
            try { return process.Id.ToString(); }
            catch (Exception error) { return "(unknown: " + Errors.Describe(error) + ")"; }
        }

        private void StopDaemon()
        {
            if (demo) return;
            Process child = daemon;
            daemon = null;
            if (child == null) return;
            try
            {
                if (!child.HasExited)
                {
                    child.Kill();
                    if (!child.WaitForExit(2000))
                    {
                        log.Append("engine: did not exit within 2 s after Kill");
                    }
                }
            }
            catch (InvalidOperationException error)
            {
                log.Append("engine: stop skipped: " + Errors.Describe(error));
            }
            catch (System.ComponentModel.Win32Exception error)
            {
                log.Append("engine: stop failed: " + Errors.Describe(error));
            }
            catch (Exception error)
            {
                log.Append("engine: stop failed: " + Errors.Describe(error));
            }
            try { child.Dispose(); }
            catch (Exception error) { log.Append("engine: dispose failed: " + Errors.Describe(error)); }
        }

        /// <summary>Result of the readiness ping loop, marshalled to the UI thread.</summary>
        private sealed class EngineReadyResult
        {
            public int Generation;
            public bool Ready;
            public bool Exited;
        }

        private string ReadConfiguredRole()
        {
            string configured = ConfigFile.ReadRole(dataDir);
            if (configured == "secondary") return "secondary";
            if (configured == "primary") return "primary";
            return "primary";
        }

        /// <summary>
        /// Writes an explicitly requested role into config.toml so a restart
        /// from the tray (or a launch without the flag) does not snap back to
        /// "primary". The flag always wins over the stored value; an already
        /// matching config is left untouched. The file is created by the
        /// daemon on first start, so a missing file is retried once the engine
        /// is up instead of being created by the GUI.
        /// </summary>
        private void PersistCommandLineRole()
        {
            if (demo || string.IsNullOrEmpty(explicitRole)) return;
            if (DateTime.UtcNow < nextRolePersistAttempt) return;
            nextRolePersistAttempt = DateTime.UtcNow.AddSeconds(2);

            string stored = ConfigFile.ReadRole(dataDir);
            if (stored == explicitRole)
            {
                rolePersistPending = false;
                return;
            }
            if (!ConfigFile.Exists(dataDir))
            {
                rolePersistPending = true;
                return;
            }

            bool wasPending = rolePersistPending;
            if (ConfigFile.SetRole(dataDir, explicitRole))
            {
                rolePersistPending = false;
                log.Append("config: saved the command-line role \"" + explicitRole + "\"");
            }
            else
            {
                rolePersistPending = true;
                if (!wasPending)
                {
                    log.Append("config: cannot save the command-line role yet; will retry");
                }
            }
        }

        /// <summary>
        /// Locate and verify the engine. The installed TandemApp.exe carries
        /// tandem.exe as an embedded resource, unpacked to the stable path
        /// %LOCALAPPDATA%\Tandem\bin\tandem.exe (firewall rules bind to the
        /// path, so a versioned name would lose them). On every start the bytes
        /// on disk are hashed and compared with the embedded build, not just
        /// with the marker: a marker that matches itself proves nothing.
        /// A mismatch is logged and announced, then the file is replaced from
        /// the resource. If the stable file is locked by a running engine, a
        /// content-named copy is verified and used for this launch. If even that
        /// fails, the engine is not started and the reason is shown.
        /// Development builds keep tandem.exe next to the GUI.
        /// </summary>
        private string ResolveDaemon()
        {
            engineResolveError = "";
            string local = Path.Combine(appDir, "tandem.exe");
            if (File.Exists(local) && new FileInfo(local).Length > 1000000)
            {
                log.Append("engine: using the development build next to the GUI");
                return local;
            }

            try
            {
                string bin = Path.Combine(
                    Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData),
                    "Tandem", "bin");
                Directory.CreateDirectory(bin);
                string stable = Path.Combine(bin, "tandem.exe");
                string marker = Path.Combine(bin, "tandem.sha256");

                using (Stream stream = Assembly.GetExecutingAssembly().GetManifestResourceStream("TandemDaemon.exe"))
                {
                    if (stream == null)
                    {
                        log.Append("engine: no embedded tandem.exe; using the installed file without verification");
                        if (File.Exists(stable)) return stable;
                        if (File.Exists(local)) return local;
                        engineResolveError = "Движок не найден. Переустановите Tandem.";
                        return null;
                    }

                    string embeddedHash = HashStream(stream);
                    string markerHash = ReadMarker(marker);
                    string installedHash = File.Exists(stable) ? HashFile(stable) : "";

                    if (installedHash.Length > 0 &&
                        string.Equals(installedHash, embeddedHash, StringComparison.OrdinalIgnoreCase))
                    {
                        if (!string.Equals(markerHash, embeddedHash, StringComparison.OrdinalIgnoreCase))
                        {
                            WriteMarker(marker, embeddedHash);
                            log.Append("engine: rewrote tandem.sha256 to match the verified engine");
                        }
                        CleanupEngines(bin, stable);
                        return stable;
                    }

                    if (installedHash.Length > 0)
                    {
                        bool markerTrustsFile = markerHash.Length > 0 &&
                            string.Equals(markerHash, installedHash, StringComparison.OrdinalIgnoreCase);
                        log.Append("engine: installed engine does not match the app resource (installed=" +
                            ShortHash(installedHash) + ", marker=" + ShortHash(markerHash) +
                            ", embedded=" + ShortHash(embeddedHash) + "); re-extracting");
                        engineNotice = markerTrustsFile
                            ? "Движок обновлён до версии приложения"
                            : "Файл движка не совпал с контрольной суммой — восстановлен из приложения";
                    }
                    else if (markerHash.Length > 0)
                    {
                        engineNotice = "Файл движка отсутствовал — восстановлен";
                    }

                    stream.Position = 0;
                    string temp = Path.Combine(bin, "tandem.exe.tmp");
                    using (FileStream file = File.Create(temp))
                    {
                        stream.CopyTo(file);
                    }

                    string tempHash = HashFile(temp);
                    if (!string.Equals(tempHash, embeddedHash, StringComparison.OrdinalIgnoreCase))
                    {
                        TryDeleteFile(temp, "engine: cannot remove the corrupt extraction");
                        engineResolveError = "Встроенный движок повреждён: контрольная сумма не совпала. Переустановите Tandem.";
                        log.Append("engine: extracted file hash does not match the embedded resource");
                        return null;
                    }

                    try
                    {
                        if (File.Exists(stable)) File.Delete(stable);
                        File.Move(temp, stable);
                        WriteMarker(marker, embeddedHash);
                        CleanupEngines(bin, stable);
                        return stable;
                    }
                    catch (Exception error)
                    {
                        // The stable engine is running (or locked by an indexer).
                        log.Append("engine: cannot replace the installed engine (probably running): " +
                            Errors.Describe(error));
                    }

                    string fallback = Path.Combine(bin, "tandem-" + embeddedHash.Substring(0, 12) + ".exe");
                    try
                    {
                        if (File.Exists(fallback) &&
                            !string.Equals(HashFile(fallback), embeddedHash, StringComparison.OrdinalIgnoreCase))
                        {
                            File.Delete(fallback);
                        }
                        if (!File.Exists(fallback)) File.Move(temp, fallback);
                        else TryDeleteFile(temp, "engine: cannot remove the temporary extraction");
                        CleanupEngines(bin, fallback);
                        log.Append("engine: using a content-named verified copy for this launch");
                        return fallback;
                    }
                    catch (Exception error)
                    {
                        TryDeleteFile(temp, "engine: cannot remove the temporary extraction");
                        engineResolveError = "Не удалось обновить движок: файл занят. Закройте Tandem и запустите снова.";
                        log.Append("engine: verified fallback extraction failed: " + Errors.Describe(error));
                        return null;
                    }
                }
            }
            catch (Exception error)
            {
                engineResolveError = "Не удалось проверить и распаковать движок: " + Errors.Describe(error);
                log.Append("engine: engine verification failed: " + Errors.Describe(error));
                return null;
            }
        }

        private string ReadMarker(string path)
        {
            try
            {
                return File.Exists(path) ? File.ReadAllText(path).Trim() : "";
            }
            catch (Exception error)
            {
                log.Append("engine: cannot read tandem.sha256: " + Errors.Describe(error));
                return "";
            }
        }

        private void WriteMarker(string path, string hash)
        {
            try { File.WriteAllText(path, hash); }
            catch (Exception error) { log.Append("engine: cannot write tandem.sha256: " + Errors.Describe(error)); }
        }

        private string HashFile(string path)
        {
            try
            {
                using (FileStream stream = new FileStream(path, FileMode.Open, FileAccess.Read,
                    FileShare.ReadWrite | FileShare.Delete))
                {
                    return HashStream(stream);
                }
            }
            catch (Exception error)
            {
                log.Append("engine: cannot hash " + path + ": " + Errors.Describe(error));
                return "";
            }
        }

        private static string ShortHash(string hash)
        {
            if (string.IsNullOrEmpty(hash)) return "-";
            return hash.Length <= 12 ? hash : hash.Substring(0, 12);
        }

        private void TryDeleteFile(string path, string context)
        {
            try
            {
                if (File.Exists(path)) File.Delete(path);
            }
            catch (Exception error)
            {
                log.Append(context + ": " + Errors.Describe(error));
            }
        }

        private static string HashStream(Stream stream)
        {
            using (SHA256 sha = SHA256.Create())
            {
                byte[] hash = sha.ComputeHash(stream);
                StringBuilder text = new StringBuilder(hash.Length * 2);
                foreach (byte value in hash) text.Append(value.ToString("x2"));
                return text.ToString();
            }
        }

        private void CleanupEngines(string bin, string keep)
        {
            try
            {
                foreach (string old in Directory.GetFiles(bin, "tandem-*.exe"))
                {
                    if (string.Equals(old, keep, StringComparison.OrdinalIgnoreCase)) continue;
                    try { File.Delete(old); }
                    catch (Exception error)
                    {
                        log.Append("engine: cannot remove an old engine copy: " + Errors.Describe(error));
                    }
                }
            }
            catch (Exception error)
            {
                log.Append("engine: cannot enumerate old engine copies: " + Errors.Describe(error));
            }
        }

        // ------------------------------------------------------------------
        // Small helpers
        // ------------------------------------------------------------------

        private void UpdateEnginePill()
        {
            if (enginePill == null) return;
            if (demo)
            {
                SetEnginePill("Демо-режим", true, RoleTone.Accent);
                return;
            }
            if (engineOnline)
            {
                SetEnginePill("Движок работает", true, RoleTone.Accent);
            }
            else if (engineFailure.Length > 0)
            {
                // The reason, not a generic "starting" label: it is the only
                // actionable thing in the title bar.
                SetEnginePill(engineFailure, false, RoleTone.Danger);
            }
            else
            {
                SetEnginePill(engineMessage, false, RoleTone.Neutral);
            }
        }

        private void SetEnginePill(string text, bool online, RoleTone tone)
        {
            if (enginePill == null) return;
            enginePill.Text = text;
            if (tone == RoleTone.Danger)
            {
                enginePill.FillColor = Theme.DangerDim;
                enginePill.TextColor = Theme.Danger;
            }
            else if (tone == RoleTone.Accent)
            {
                enginePill.FillColor = Theme.AccentDim;
                enginePill.TextColor = Theme.AccentHover;
            }
            else
            {
                enginePill.FillColor = Theme.CardAlt;
                enginePill.TextColor = Theme.Muted;
            }
            enginePill.BorderColor = Color.Empty;
            int width = TextRenderer.MeasureText(text, Theme.SmallBold, new Size(400, 20),
                TextFormatFlags.NoPadding | TextFormatFlags.NoPrefix | TextFormatFlags.SingleLine).Width + S(28);
            if (width < S(92)) width = S(92);
            enginePill.Width = width;
            enginePill.Left = minimizeButton.Left - S(16) - width;
            if (enginePill.Left < S(430)) enginePill.Left = S(430);
            enginePill.Invalidate();
        }

        private void ShowToast(string text, Color color)
        {
            if (toast == null || string.IsNullOrEmpty(text)) return;
            toastLabel.Text = text;
            // The toast is a card, not the hero: white-on-white made every
            // light-theme toast unreadable.
            toastLabel.ForeColor = Theme.Ink;
            toastDot.DotColor = color;
            int width;
            using (Graphics graphics = CreateGraphics())
            {
                width = Txt.Width(graphics, text, Theme.Body) + S(60);
            }
            if (width < S(220)) width = S(220);
            if (width > S(620)) width = S(620);
            toast.Size = new Size(width, S(40));
            toastLabel.Width = width - S(46);
            toast.Left = (ClientSize.Width - width) / 2;
            toast.Top = ClientSize.Height - S(24) - S(40);
            toast.Visible = true;
            toast.BringToFront();
            toastUntil = DateTime.UtcNow.AddSeconds(5);
        }

        private string AnimationDots(string text)
        {
            int dots = searchPhase;
            StringBuilder value = new StringBuilder(text);
            for (int i = 0; i < dots; i++) value.Append('.');
            return value.ToString();
        }

        private static string HumanCount(int count)
        {
            if (count == 0) return "нет";
            return count + " " + Plural(count, "компьютер", "компьютера", "компьютеров");
        }

        private static string HumanFiles(long count)
        {
            if (count == 1) return "1 файл";
            return count + " " + Plural((int)count, "файл", "файла", "файлов");
        }

        private static string HumanTransfers(int count)
        {
            return count + " " + Plural(count, "передача", "передачи", "передач");
        }

        private static string Plural(int count, string one, string few, string many)
        {
            int mod100 = count % 100;
            int mod10 = count % 10;
            if (mod100 >= 11 && mod100 <= 14) return many;
            if (mod10 == 1) return one;
            if (mod10 >= 2 && mod10 <= 4) return few;
            return many;
        }

        private static bool IsNoPeerError(string error)
        {
            if (string.IsNullOrEmpty(error)) return false;
            string text = error.ToLowerInvariant();
            return text.IndexOf("no peer connected", StringComparison.Ordinal) >= 0 ||
                   text.IndexOf("no peer", StringComparison.Ordinal) >= 0;
        }

        private static bool SameId(string left, string right)
        {
            if (string.IsNullOrEmpty(left) || string.IsNullOrEmpty(right)) return false;
            return string.Equals(left, right, StringComparison.OrdinalIgnoreCase);
        }

        private static int SideIndex(string side)
        {
            if (side == "left") return 0;
            if (side == "top") return 2;
            if (side == "bottom") return 3;
            return 1;
        }

        private static string SideOfIndex(int index)
        {
            if (index == 0) return "left";
            if (index == 2) return "top";
            if (index == 3) return "bottom";
            return "right";
        }

        private static string SideLabel(string side)
        {
            if (side == "left") return "Слева";
            if (side == "top") return "Сверху";
            if (side == "bottom") return "Снизу";
            return "Справа";
        }

        private static bool ValidateHost(string host)
        {
            if (string.IsNullOrEmpty(host) || host.Length > 253) return false;
            foreach (char c in host)
            {
                if (!(char.IsLetterOrDigit(c) || c == '.' || c == '-' || c == ':' || c == '[' || c == ']')) return false;
            }
            return true;
        }

        private static bool ValidateCode(string codeText)
        {
            if (codeText.Length < 4 || codeText.Length > 16) return false;
            foreach (char c in codeText)
            {
                if (!(char.IsLetterOrDigit(c) || c == '-')) return false;
            }
            return true;
        }
    }

    /// <summary>Callback for a completed control command.</summary>
    internal delegate void CommandCallback(ControlReply reply);

    internal enum RoleTone
    {
        Neutral,
        Accent,
        Warn,
        Danger
    }

    /// <summary>Borderless title-bar background with a hairline bottom edge.</summary>
    internal sealed class TitleChrome : Panel
    {
        public TitleChrome()
        {
            SetStyle(ControlStyles.UserPaint
                | ControlStyles.AllPaintingInWmPaint
                | ControlStyles.OptimizedDoubleBuffer
                | ControlStyles.ResizeRedraw, true);
            BackColor = Theme.Sidebar;
        }

        protected override void OnPaint(PaintEventArgs e)
        {
            base.OnPaint(e);
            using (Pen pen = new Pen(Theme.Border))
            {
                e.Graphics.DrawLine(pen, 0, Height - 1, Width, Height - 1);
            }
        }
    }

    /// <summary>Sidebar background: a tone step, no right border.</summary>
    internal sealed class SidePanel : Panel
    {
        public SidePanel()
        {
            SetStyle(ControlStyles.UserPaint
                | ControlStyles.AllPaintingInWmPaint
                | ControlStyles.OptimizedDoubleBuffer
                | ControlStyles.ResizeRedraw, true);
            BackColor = Theme.Sidebar;
        }
    }

    /// <summary>Lets the user drag a borderless window by its chrome.</summary>
    internal static class MouseDrag
    {
        public static void Attach(Control control, Form form)
        {
            control.MouseDown += delegate(object sender, MouseEventArgs e)
            {
                if (e.Button != MouseButtons.Left) return;
                Native.Drag(form.Handle);
            };
        }
    }

    /// <summary>One row in a device list with a real action button.</summary>
    internal sealed class DeviceRow : RoundedPanel
    {
        public RoundedButton Action;
        public RoundedButton SecondaryAction;
        private readonly float scale;
        private readonly IconBadge icon;
        private readonly Label nameLabel;
        private readonly Label detailLabel;
        private readonly Pill badge;

        public DeviceRow(float scale)
        {
            this.scale = scale <= 0f ? 1f : scale;
            Radius = 10;
            Fill = Theme.Card;
            SurfaceColor = Theme.Bg;
            DrawBorder = false;
            Size = new Size(Px(712), Px(68));

            icon = new IconBadge();
            icon.Icon = Glyph.Devices;
            icon.SurfaceColor = Theme.Card;
            icon.FillColor = Theme.CardAlt;
            icon.IconColor = Theme.Muted;
            icon.Size = new Size(Px(36), Px(36));
            icon.Location = new Point(Px(16), Px(16));
            Controls.Add(icon);

            nameLabel = Theme.MakeLabel("", Theme.H3, Theme.Ink, Theme.Card, Px(64), Px(9), Px(330), Px(22));
            nameLabel.AutoEllipsis = true;
            Controls.Add(nameLabel);

            detailLabel = Theme.MakeLabel("", Theme.Small, Theme.Muted, Theme.Card, Px(64), Px(32), Px(360), Px(18));
            detailLabel.AutoEllipsis = true;
            Controls.Add(detailLabel);

            badge = new Pill();
            badge.SurfaceColor = Theme.Card;
            badge.Size = new Size(Px(112), Px(24));
            Controls.Add(badge);

            Action = new RoundedButton();
            Action.Kind = ButtonKind.Secondary;
            Action.Size = new Size(Px(132), Px(34));
            Action.SurfaceColor = Theme.Card;
            Action.Font = Theme.SmallBold;
            Controls.Add(Action);

            SecondaryAction = new RoundedButton();
            SecondaryAction.Kind = ButtonKind.Secondary;
            SecondaryAction.Size = new Size(Px(126), Px(34));
            SecondaryAction.SurfaceColor = Theme.Card;
            SecondaryAction.Font = Theme.SmallBold;
            SecondaryAction.Text = "Подключить";
            SecondaryAction.Visible = false;
            Controls.Add(SecondaryAction);

            LayoutActions();
        }

        private int Px(int value)
        {
            return (int)Math.Round(value * scale);
        }

        private void LayoutActions()
        {
            int right = Px(20);
            if (!Action.Visible)
            {
                badge.Left = Width - right - badge.Width;
                badge.Top = (Height - badge.Height) / 2;
                int emptyWidth = badge.Left - nameLabel.Left - Px(12);
                if (emptyWidth < Px(120)) emptyWidth = Px(120);
                nameLabel.Width = emptyWidth;
                detailLabel.Width = emptyWidth;
                return;
            }
            Action.Top = (Height - Action.Height) / 2;
            Action.Left = Width - right - Action.Width;
            SecondaryAction.Top = Action.Top;
            if (SecondaryAction.Visible)
            {
                SecondaryAction.Left = Action.Left - Px(8) - SecondaryAction.Width;
                badge.Left = SecondaryAction.Left - Px(10) - badge.Width;
            }
            else
            {
                badge.Left = Action.Left - Px(10) - badge.Width;
            }
            badge.Top = (Height - badge.Height) / 2;
            int nameWidth = badge.Left - nameLabel.Left - Px(12);
            if (nameWidth < Px(120)) nameWidth = Px(120);
            nameLabel.Width = nameWidth;
            detailLabel.Width = nameWidth;
        }

        /// <summary>Hides row actions for the non-actionable "nearby primary" state.</summary>
        public void HideActions()
        {
            Action.Visible = false;
            SecondaryAction.Visible = false;
            LayoutActions();
        }

        /// <summary>Adds a connect action beside "Забыть" for an offline trusted peer.</summary>
        public void ShowConnectAction(EventHandler handler)
        {
            SecondaryAction.Text = "Подключить";
            SecondaryAction.Kind = ButtonKind.Secondary;
            SecondaryAction.Invalidate();
            SecondaryAction.Visible = true;
            if (handler != null) SecondaryAction.Click += handler;
            LayoutActions();
        }

        /// <summary>Adds a quiet secondary action such as "Забыть" next to "Отключить".</summary>
        public void ShowSecondaryAction(string text, ButtonKind kind, EventHandler handler)
        {
            SecondaryAction.Text = text;
            SecondaryAction.Kind = kind;
            SecondaryAction.Invalidate();
            SecondaryAction.Visible = true;
            if (handler != null) SecondaryAction.Click += handler;
            LayoutActions();
        }

        public void Configure(string name, string detail, Glyph glyph, string badgeText,
            RoleTone tone, string actionText, ButtonKind kind)
        {
            nameLabel.Text = name;
            detailLabel.Text = detail;
            icon.Icon = glyph;
            Action.Text = actionText;
            Action.Kind = kind;
            Action.Invalidate();

            badge.Text = badgeText;
            badge.ShowDot = tone != RoleTone.Neutral;
            int badgeTextWidth = TextRenderer.MeasureText(badgeText, Theme.MetaBold,
                new Size(400, 20), TextFormatFlags.NoPadding | TextFormatFlags.SingleLine | TextFormatFlags.NoPrefix).Width;
            badge.Width = Math.Max(Px(68), badgeTextWidth + Px(30));
            if (tone == RoleTone.Accent)
            {
                badge.FillColor = Theme.AccentDim;
                badge.TextColor = Theme.AccentHover;
            }
            else if (tone == RoleTone.Warn)
            {
                badge.FillColor = Theme.WarnDim;
                badge.TextColor = Theme.Warn;
            }
            else if (tone == RoleTone.Danger)
            {
                badge.FillColor = Theme.DangerDim;
                badge.TextColor = Theme.Danger;
            }
            else
            {
                badge.FillColor = Theme.CardAlt;
                badge.TextColor = Theme.Muted;
            }
            badge.BorderColor = Color.Empty;
            badge.Invalidate();
            LayoutActions();
        }
    }

    /// <summary>Custom-painted transfer row with direction, progress and status.</summary>
    internal sealed class TransferRow : Control
    {
        private TransferRecord record;
        private bool last;

        public TransferRow()
        {
            SetStyle(ControlStyles.UserPaint
                | ControlStyles.AllPaintingInWmPaint
                | ControlStyles.OptimizedDoubleBuffer
                | ControlStyles.ResizeRedraw, true);
            SetStyle(ControlStyles.Selectable, false);
            TabStop = false;
            BackColor = Theme.Card;
        }

        public void Bind(TransferRecord value, bool isLast)
        {
            record = value;
            last = isLast;
            Invalidate();
        }

        protected override void OnPaint(PaintEventArgs e)
        {
            Graphics g = e.Graphics;
            g.SmoothingMode = SmoothingMode.AntiAlias;
            using (SolidBrush back = new SolidBrush(Theme.Card))
            {
                g.FillRectangle(back, ClientRectangle);
            }
            if (record == null) return;

            float s = Height / 68f;
            bool receive = string.Equals(record.Direction, "receive", StringComparison.OrdinalIgnoreCase);
            Color iconColor = Theme.Accent;
            Color iconFill = Theme.AccentDim;
            using (SolidBrush fill = new SolidBrush(iconFill))
            {
                g.FillEllipse(fill, Px(18, s), Px(18, s), Px(32, s), Px(32, s));
            }
            Icons.Draw(g, receive ? Glyph.Download : Glyph.Upload,
                new RectangleF(Px(26, s), Px(26, s), Px(16, s), Px(16, s)), iconColor, 1.8f);

            string title = string.IsNullOrEmpty(record.Detail)
                ? Fmt.FileCount(record.Files)
                : record.Detail;
            Txt.Draw(g, title, Theme.BodyBold, Theme.Ink,
                new Rectangle(Px(64, s), Px(8, s), Width - Px(64, s) - Px(210, s), Px(20, s)),
                TextFormatFlags.Left | TextFormatFlags.SingleLine | TextFormatFlags.NoPadding |
                TextFormatFlags.NoPrefix | TextFormatFlags.EndEllipsis);

            string meta = Fmt.TransferDirection(record.Direction);
            if (record.Files > 1) meta += " · " + Fmt.FileCount(record.Files);
            meta += " · " + Fmt.Bytes(record.TotalBytes);
            Txt.Draw(g, meta, Theme.Meta, Theme.Muted,
                new Rectangle(Px(64, s), Px(28, s), Px(400, s), Px(16, s)), Txt.Left);

            int percent = Fmt.Percent(record);
            Rectangle progressRect = new Rectangle(Px(64, s), Px(50, s), Width - Px(64, s) - Px(210, s), Px(5, s));
            using (SolidBrush track = new SolidBrush(Theme.CardAlt))
            using (GraphicsPath path = Theme.Round(progressRect, Px(2, s)))
            {
                g.FillPath(track, path);
            }
            if (percent > 0)
            {
                int width = Math.Max(Px(5, s), progressRect.Width * percent / 100);
                Rectangle fillRect = new Rectangle(progressRect.X, progressRect.Y, width, progressRect.Height);
                Color fillColor = record.Status == "failed" ? Theme.Danger :
                    (record.Status == "done" ? Theme.Border : Theme.Accent);
                using (SolidBrush fill = new SolidBrush(fillColor))
                using (GraphicsPath path = Theme.Round(fillRect, Px(2, s)))
                {
                    g.FillPath(fill, path);
                }
            }

            string statusText;
            Color statusColor;
            Glyph statusGlyph;
            if (record.Status == "failed")
            {
                statusText = "Ошибка";
                statusColor = Theme.Danger;
                statusGlyph = Glyph.Alert;
            }
            else if (record.Status == "done")
            {
                statusText = "Готово";
                statusColor = Theme.Muted;
                statusGlyph = Glyph.Check;
            }
            else if (record.Status == "pending")
            {
                statusText = "В очереди";
                statusColor = Theme.Warn;
                statusGlyph = Glyph.Clock;
            }
            else
            {
                statusText = "Передаётся";
                statusColor = Theme.Accent;
                statusGlyph = Glyph.Upload;
            }

            int statusRight = Width - Px(18, s);
            int statusTextWidth = Px(96, s);
            Icons.Draw(g, statusGlyph, new RectangleF(statusRight - statusTextWidth - Px(18, s), Px(14, s), Px(12, s), Px(12, s)),
                statusColor, 1.7f);
            Txt.Draw(g, statusText, Theme.SmallBold, statusColor,
                new Rectangle(statusRight - statusTextWidth, Px(10, s), statusTextWidth, Px(20, s)), Txt.RightCenter);

            string detail = record.TotalBytes > 0
                ? percent + "% · " + Fmt.Bytes(record.Transferred) + " из " + Fmt.Bytes(record.TotalBytes)
                : Fmt.Bytes(record.Transferred);
            Txt.Draw(g, detail, Theme.Tiny, Theme.Faint,
                new Rectangle(statusRight - Px(190, s), Px(32, s), Px(190, s), Px(16, s)), Txt.RightCenter);

            if (!last)
            {
                using (Pen pen = new Pen(Theme.Border))
                {
                    g.DrawLine(pen, Px(8, s), Height - 1, Width - Px(8, s), Height - 1);
                }
            }
        }

        private static int Px(int value, float scale)
        {
            return (int)Math.Round(value * scale);
        }
    }
}
