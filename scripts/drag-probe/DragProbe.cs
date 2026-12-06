// Real-OLE drag probe for the Tandem drag bridge.
//
// Build (Windows, .NET Framework 4.x):
//   %WINDIR%\Microsoft.NET\Framework64\v4.0.30319\csc.exe /nologo /target:exe
//       /out:DragProbe.exe DragProbe.cs
//
// Usage:
//   DragProbe.exe <file> <x> <y> [outFile]
//
// The process opens a small topmost form, presses the left button over it and
// starts a real OLE drag of <file> from the form's own MouseDown handler (the
// canonical OLE flow). A background thread then moves the OS cursor in small
// steps to screen point (x, y), holds there for 700 ms and releases the
// button, which makes OLE call Drop on the window under the cursor. The
// resulting DragDropEffects value is written as `effect=<n>` to outFile (and
// stdout).
//
// The process is deliberately defensive: the left button is always released,
// the original cursor position is restored, and a watchdog terminates the
// process after ~10 seconds so an unattended run cannot leave the desktop in
// a pressed-button state.

using System;
using System.Diagnostics;
using System.Drawing;
using System.IO;
using System.Runtime.InteropServices;
using System.Threading;
using System.Windows.Forms;

internal static class DragProbe
{
    private const uint MOUSEEVENTF_LEFTDOWN = 0x0002;
    private const uint MOUSEEVENTF_LEFTUP = 0x0004;
    private const uint MOUSEEVENTF_MOVE = 0x0001;

    private const int STEP_COUNT = 10;
    private const int STEP_DELAY_MS = 30;
    private const int HOVER_BEFORE_MOVE_MS = 250;
    private const int HOLD_AT_TARGET_MS = 700;
    private const int WATCHDOG_MS = 10000;
    private const int VK_LBUTTON = 0x01;

    [StructLayout(LayoutKind.Sequential)]
    private struct POINT
    {
        public int X;
        public int Y;
    }

    [DllImport("user32.dll", SetLastError = true)]
    private static extern bool SetCursorPos(int x, int y);

    [DllImport("user32.dll", SetLastError = true)]
    private static extern bool GetCursorPos(out POINT point);

    [DllImport("user32.dll")]
    private static extern void mouse_event(uint flags, int dx, int dy, uint data, UIntPtr extraInfo);

    [DllImport("user32.dll")]
    private static extern short GetAsyncKeyState(int vk);

    [DllImport("user32.dll")]
    private static extern IntPtr GetForegroundWindow();

    [DllImport("user32.dll")]
    private static extern bool SetForegroundWindow(IntPtr window);

    [DllImport("user32.dll")]
    private static extern IntPtr WindowFromPoint(POINT point);

    [DllImport("user32.dll")]
    private static extern IntPtr GetCapture();

    [DllImport("user32.dll", CharSet = CharSet.Unicode)]
    private static extern int GetClassName(IntPtr window, System.Text.StringBuilder buffer, int size);

    [DllImport("user32.dll", CharSet = CharSet.Unicode)]
    private static extern int GetWindowText(IntPtr window, System.Text.StringBuilder buffer, int size);

    [DllImport("user32.dll")]
    private static extern uint GetWindowThreadProcessId(IntPtr window, out uint processId);

    [DllImport("user32.dll")]
    private static extern int GetWindowLong(IntPtr window, int index);

    [StructLayout(LayoutKind.Sequential)]
    private struct RECT
    {
        public int Left;
        public int Top;
        public int Right;
        public int Bottom;
    }

    [DllImport("user32.dll")]
    private static extern bool GetWindowRect(IntPtr window, out RECT rect);

    [DllImport("user32.dll", SetLastError = true)]
    private static extern bool SetWindowPos(
        IntPtr window, IntPtr insertAfter, int x, int y, int width, int height, uint flags);

    private static readonly IntPtr HWND_TOPMOST = new IntPtr(-1);
    private const uint SWP_NOSIZE = 0x0001;
    private const uint SWP_NOMOVE = 0x0002;
    private const uint SWP_NOACTIVATE = 0x0010;
    private const uint SWP_SHOWWINDOW = 0x0040;

    private static string DescribeRect(IntPtr window)
    {
        RECT rect;
        if (!GetWindowRect(window, out rect))
        {
            return "?";
        }
        return rect.Left + "," + rect.Top + "," + rect.Right + "," + rect.Bottom;
    }

    private static string DescribeWindow(IntPtr window)
    {
        if (window == IntPtr.Zero)
        {
            return "0";
        }
        System.Text.StringBuilder className = new System.Text.StringBuilder(256);
        System.Text.StringBuilder title = new System.Text.StringBuilder(256);
        GetClassName(window, className, className.Capacity);
        GetWindowText(window, title, title.Capacity);
        uint processId;
        GetWindowThreadProcessId(window, out processId);
        int exStyle = GetWindowLong(window, -20);
        return window.ToInt64() + " class='" + className + "' title='" + title +
            "' pid=" + processId + " ex=0x" + exStyle.ToString("X8");
    }

    private static readonly object Gate = new object();
    private static ProbeForm form;
    private static string filePath;
    private static string outFile;
    private static int targetX;
    private static int targetY;
    private static int effect = -1;
    private static bool released;
    private static bool movedToTarget;
    private static bool watchdogFired;
    private static bool written;
    private static bool started;
    private static bool prepared;
    private static System.Windows.Forms.Timer fallbackTimer;
    private static POINT originalCursor;
    private static bool haveOriginalCursor;

    [STAThread]
    private static void Main(string[] args)
    {
        if (args.Length < 3)
        {
            Console.Error.WriteLine("usage: DragProbe <file> <x> <y> [outFile]");
            Environment.Exit(2);
        }

        filePath = Path.GetFullPath(args[0]);
        if (!File.Exists(filePath))
        {
            Console.Error.WriteLine("file not found: " + filePath);
            Environment.Exit(2);
        }
        if (!int.TryParse(args[1], out targetX) || !int.TryParse(args[2], out targetY))
        {
            Console.Error.WriteLine("x and y must be integers");
            Environment.Exit(2);
        }
        if (args.Length > 3 && args[3].Trim().Length > 0)
        {
            outFile = Path.GetFullPath(args[3]);
        }

        Thread watchdog = new Thread(Watchdog);
        watchdog.IsBackground = true;
        watchdog.Start();

        Application.EnableVisualStyles();
        form = new ProbeForm();
        form.Text = "Tandem drag probe";
        form.ShowInTaskbar = false;
        form.FormBorderStyle = FormBorderStyle.None;
        form.StartPosition = FormStartPosition.Manual;
        form.Bounds = new Rectangle(200, 200, 260, 140);
        form.TopMost = true;
        form.BackColor = Color.FromArgb(255, 245, 158);

        form.Shown += delegate { form.BeginInvoke(new Action(PrepareDrag)); };
        Application.Run(form);
    }

    /// <summary>
    /// Runs on the UI thread before the mouse down is dispatched. Presses the
    /// left button over the form and returns so the message loop can deliver
    /// WM_LBUTTONDOWN to <see cref="ProbeForm.OnMouseDown"/>.
    /// </summary>
    private static void PrepareDrag()
    {
        if (prepared)
        {
            return;
        }
        prepared = true;

        haveOriginalCursor = GetCursorPos(out originalCursor);
        Point start = new Point(form.Left + form.Width / 2, form.Top + form.Height / 2);

        form.Activate();
        SetForegroundWindow(form.Handle);
        Thread.Sleep(200);

        // WS_EX_TOPMOST has to be present at window creation (see CreateParams
        // below). A window created without it can stay behind a full-screen
        // browser even after a later SetWindowPos(HWND_TOPMOST), which would
        // steal the synthetic click before OLE can start the drag.
        SetWindowPos(
            form.Handle,
            HWND_TOPMOST,
            0, 0, 0, 0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW);
        int topmostError = Marshal.GetLastWin32Error();
        form.TopMost = true;
        Trace("SetWindowPos error=" + topmostError + " topmost=" +
            GetWindowLong(form.Handle, -20).ToString("X8") +
            " foreground=" + DescribeWindow(GetForegroundWindow()));
        Thread.Sleep(100);

        bool setOk = SetCursorPos(start.X, start.Y);
        POINT afterSet;
        GetCursorPos(out afterSet);
        Trace("prepare set=" + setOk + " start=" + start.X + "," + start.Y +
            " cursor=" + afterSet.X + "," + afterSet.Y +
            " form=" + form.Handle + " visible=" + form.Visible +
            " ex=0x" + GetWindowLong(form.Handle, -20).ToString("X8") +
            " rect=" + DescribeRect(form.Handle) +
            " foreground=" + DescribeWindow(GetForegroundWindow()) +
            " windowAtPoint=" + DescribeWindow(WindowFromPoint(new POINT { X = start.X, Y = start.Y })) +
            " capture=" + GetCapture());

        // A system-modal window (for example the Windows Firewall prompt that
        // a freshly built tandem.exe can trigger) blocks synthetic input and
        // would leave the drag loop stuck. Refuse to press the button unless
        // the probe window is really the window under the cursor.
        IntPtr hit = WindowFromPoint(new POINT { X = start.X, Y = start.Y });
        if (hit != form.Handle)
        {
            Trace("blocked: window at target start is " + DescribeWindow(hit));
            effect = -2;
            if (haveOriginalCursor)
            {
                SetCursorPos(originalCursor.X, originalCursor.Y);
            }
            WriteResult();
            form.BeginInvoke(new Action(delegate { form.Close(); }));
            return;
        }

        mouse_event(MOUSEEVENTF_LEFTDOWN, 0, 0, 0, UIntPtr.Zero);
        Trace("LEFTDOWN keyState=0x" + ((short)GetAsyncKeyState(VK_LBUTTON)).ToString("X4") +
            " capture=" + GetCapture());

        // If the click was not delivered to the form for any reason, start the
        // drag from a timer tick anyway; the button state is already down.
        // A Windows Forms timer is used instead of BeginInvoke so queued mouse
        // input is dispatched before the fallback runs.
        fallbackTimer = new System.Windows.Forms.Timer();
        fallbackTimer.Interval = 400;
        fallbackTimer.Tick += delegate
        {
            fallbackTimer.Stop();
            lock (Gate)
            {
                if (started) { return; }
            }
            Trace("fallback timer: starting the drag without MouseDown");
            StartDrag();
        };
        fallbackTimer.Start();
    }

    /// <summary>
    /// Runs on the UI thread while the left button is down and hands control to
    /// OLE. Blocks until the drag ends.
    /// </summary>
    private static void StartDrag()
    {
        lock (Gate)
        {
            if (started)
            {
                return;
            }
            started = true;
        }

        Trace("StartDrag keyState=0x" + ((short)GetAsyncKeyState(VK_LBUTTON)).ToString("X4"));
        Point start = new Point(form.Left + form.Width / 2, form.Top + form.Height / 2);

        try
        {
            Thread mover = new Thread(new ThreadStart(delegate { MoveAndDrop(start); }));
            mover.IsBackground = true;
            mover.Start();

            DataObject data = new DataObject(DataFormats.FileDrop, new string[] { filePath });
            Trace("calling DoDragDrop");
            Stopwatch clock = Stopwatch.StartNew();
            effect = (int)form.DoDragDrop(data, DragDropEffects.Copy);
            clock.Stop();
            Trace("DoDragDrop returned effect=" + effect + " after " + clock.ElapsedMilliseconds + " ms");
        }
        catch (Exception error)
        {
            Console.Error.WriteLine("probe failed: " + error);
        }
        finally
        {
            ReleaseButton();
            if (haveOriginalCursor)
            {
                SetCursorPos(originalCursor.X, originalCursor.Y);
            }
            WriteResult();
            form.BeginInvoke(new Action(delegate { form.Close(); }));
        }
    }

    private static void MoveAndDrop(Point start)
    {
        try
        {
            Thread.Sleep(HOVER_BEFORE_MOVE_MS);
            Trace("mover starts");
            for (int step = 1; step <= STEP_COUNT; step++)
            {
                if (IsReleased())
                {
                    return;
                }
                int x = start.X + (targetX - start.X) * step / STEP_COUNT;
                int y = start.Y + (targetY - start.Y) * step / STEP_COUNT;
                SetCursorPos(x, y);
                // A zero-delta move flushes a WM_MOUSEMOVE through the OLE
                // drag loop even when SetCursorPos lands on the same pixel.
                mouse_event(MOUSEEVENTF_MOVE, 0, 0, 0, UIntPtr.Zero);
                if (step == 1 || step == STEP_COUNT)
                {
                    Trace("moved to " + x + "," + y);
                }
                Thread.Sleep(STEP_DELAY_MS);
            }

            SetCursorPos(targetX, targetY);
            mouse_event(MOUSEEVENTF_MOVE, 0, 0, 0, UIntPtr.Zero);
            movedToTarget = true;
            Thread.Sleep(HOLD_AT_TARGET_MS);

            if (!IsReleased())
            {
                Trace("releasing at " + targetX + "," + targetY + " keyState=0x" +
                    ((short)GetAsyncKeyState(VK_LBUTTON)).ToString("X4"));
                ReleaseButton();
            }
        }
        catch (Exception error)
        {
            Console.Error.WriteLine("mover failed: " + error);
            ReleaseButton();
        }
    }

    private static void Watchdog()
    {
        Thread.Sleep(WATCHDOG_MS);
        watchdogFired = true;
        ReleaseButton();
        WriteResult();
        Console.Error.WriteLine("watchdog: releasing the drag after " + WATCHDOG_MS + " ms");
        try
        {
            if (form != null && form.IsHandleCreated)
            {
                form.BeginInvoke(new Action(delegate { form.Close(); }));
            }
        }
        catch (Exception)
        {
            // Fall through to the hard exit below.
        }

        // Never leave the process (or a captured drag) behind.
        Thread.Sleep(500);
        Environment.Exit(3);
    }

    private static void ReleaseButton()
    {
        lock (Gate)
        {
            if (released)
            {
                return;
            }
            released = true;
        }
        mouse_event(MOUSEEVENTF_LEFTUP, 0, 0, 0, UIntPtr.Zero);
    }

    private static bool IsReleased()
    {
        lock (Gate)
        {
            return released || watchdogFired;
        }
    }

    private static void Trace(string text)
    {
        Console.WriteLine("[" + DateTime.Now.ToString("HH:mm:ss.fff") + "] " + text);
    }

    private static void WriteResult()
    {
        string text =
            "effect=" + effect + Environment.NewLine +
            "released=" + (IsReleased() ? "true" : "false") + Environment.NewLine +
            "movedToTarget=" + (movedToTarget ? "true" : "false") + Environment.NewLine +
            "watchdog=" + (watchdogFired ? "true" : "false") + Environment.NewLine +
            "target=" + targetX + "," + targetY + Environment.NewLine;

        lock (Gate)
        {
            if (written)
            {
                return;
            }
            written = true;
        }

        Console.Write(text);
        if (outFile != null)
        {
            try
            {
                string directory = Path.GetDirectoryName(outFile);
                if (!string.IsNullOrEmpty(directory))
                {
                    Directory.CreateDirectory(directory);
                }
                File.WriteAllText(outFile, text);
            }
            catch (Exception error)
            {
                Console.Error.WriteLine("cannot write " + outFile + ": " + error.Message);
            }
        }
    }

    private sealed class ProbeForm : Form
    {
        private bool sawMove;

        protected override CreateParams CreateParams
        {
            get
            {
                CreateParams parameters = base.CreateParams;
                parameters.ExStyle |= 0x00000008; // WS_EX_TOPMOST
                return parameters;
            }
        }

        protected override void OnMouseDown(MouseEventArgs e)
        {
            base.OnMouseDown(e);
            if (e.Button == MouseButtons.Left)
            {
                Trace("form MouseDown");
                StartDrag();
            }
        }

        protected override void OnMouseMove(MouseEventArgs e)
        {
            base.OnMouseMove(e);
            if (!sawMove)
            {
                sawMove = true;
                Trace("form MouseMove");
            }
        }

        protected override void OnActivated(EventArgs e)
        {
            base.OnActivated(e);
            Trace("form Activated");
        }

        protected override void OnPaint(PaintEventArgs e)
        {
            base.OnPaint(e);
            TextRenderer.DrawText(
                e.Graphics,
                "Tandem drag probe\r\n" + targetX + "," + targetY,
                Font,
                ClientRectangle,
                Color.Black,
                TextFormatFlags.HorizontalCenter | TextFormatFlags.VerticalCenter);
        }
    }
}
