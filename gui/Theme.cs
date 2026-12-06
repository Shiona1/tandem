// Tandem design system: calm Windows 11 utility tokens, type scale and the
// custom-painted controls the app is built from. Light is the default; dark is
// a first-class alternative. Everything is drawn by hand so the window does
// not fall back to the 2003 WinForms look.
//
// C# 5 / .NET Framework 4.0: no interpolation, no null-conditional, no tuples.

using System;
using System.Drawing;
using System.Drawing.Drawing2D;
using System.Drawing.Imaging;
using System.Windows.Forms;
using Microsoft.Win32;

namespace Tandem
{
    /// <summary>Palette, fonts and shared drawing helpers.</summary>
    internal static class Theme
    {
        // Spacing and shape tokens from docs/DESIGN.md.
        public const int PageMargin = 28;
        public const int BlockGap = 16;
        public const int CardGap = 8;
        public const int CardPadding = 20;
        public const int CardRadius = 12;
        public const int ButtonRadius = 8;
        public const int InputRadius = 8;
        public const int HeroRadius = 16;
        public const int SidebarWidth = 212;

        // Light (default) and dark roles. Configure swaps these before the
        // first control is built.
        public static Color Bg;
        public static Color Canvas;
        public static Color Sidebar;
        public static Color Card;
        public static Color CardAlt;
        public static Color CardHover;
        public static Color Border;
        public static Color BorderSoft;
        public static Color Ink;
        public static Color Text;
        public static Color Muted;
        public static Color Faint;
        public static Color Accent;
        public static Color AccentHover;
        public static Color AccentDown;
        public static Color AccentInk;
        public static Color AccentDim;
        public static Color Danger;
        public static Color DangerDim;
        public static Color Warn;
        public static Color WarnDim;
        public static Color Hero;
        public static Color HeroText;
        public static Color HeroMuted;
        public static Color HeroFaint;
        public static Color HeroLine;
        public static Color HeroGhost;
        public static Color HeroGhostHover;
        public static Color HeroAccent;
        public static Color HeroWarn;
        public static Color HeroDanger;
        public static Color Thumb;
        public static Color ThumbChecked;
        public static Color Dash;
        public static Color FocusRing;

        public static bool IsDark;
        public static string Mode = "light";
        public static string Preference = "light";

        public static readonly Font H1 = new Font("Segoe UI Semibold", 21f, FontStyle.Regular, GraphicsUnit.Point);
        public static readonly Font H2 = new Font("Segoe UI Semibold", 15f, FontStyle.Regular, GraphicsUnit.Point);
        public static readonly Font H3 = new Font("Segoe UI Semibold", 12f, FontStyle.Regular, GraphicsUnit.Point);
        public static readonly Font Status = new Font("Segoe UI Semibold", 28f, FontStyle.Regular, GraphicsUnit.Point);
        public static readonly Font StatValue = new Font("Segoe UI Semibold", 22f, FontStyle.Regular, GraphicsUnit.Point);
        public static readonly Font Drop = new Font("Segoe UI Semibold", 18f, FontStyle.Regular, GraphicsUnit.Point);
        public static readonly Font Unit = new Font("Segoe UI Semibold", 11f, FontStyle.Regular, GraphicsUnit.Point);
        public static readonly Font Body = new Font("Segoe UI", 10.5f, FontStyle.Regular, GraphicsUnit.Point);
        public static readonly Font BodyBold = new Font("Segoe UI Semibold", 10.5f, FontStyle.Regular, GraphicsUnit.Point);
        public static readonly Font Wordmark = new Font("Segoe UI Semibold", 14f, FontStyle.Regular, GraphicsUnit.Point);
        public static readonly Font Small = new Font("Segoe UI", 9.5f, FontStyle.Regular, GraphicsUnit.Point);
        public static readonly Font SmallBold = new Font("Segoe UI Semibold", 9.5f, FontStyle.Regular, GraphicsUnit.Point);
        public static readonly Font Meta = new Font("Segoe UI", 9f, FontStyle.Regular, GraphicsUnit.Point);
        public static readonly Font MetaBold = new Font("Segoe UI Semibold", 9f, FontStyle.Regular, GraphicsUnit.Point);
        public static readonly Font Tiny = Meta;
        public static readonly Font TinyBold = MetaBold;
        public static readonly Font Mono = new Font("Consolas", 9.5f, FontStyle.Regular, GraphicsUnit.Point);
        public static readonly Font MonoCode = new Font("Consolas", 13f, FontStyle.Bold, GraphicsUnit.Point);

        static Theme()
        {
            Configure("light");
        }

        /// <summary>
        /// Selects the light or dark token set. Call this once, before any
        /// control is constructed. Unknown values fall back to light.
        /// </summary>
        public static void Configure(string mode)
        {
            string wanted = mode == null ? "light" : mode.Trim().ToLowerInvariant();
            if (wanted != "dark" && wanted != "system") wanted = "light";
            Preference = wanted;
            bool dark = wanted == "dark" || (wanted == "system" && SystemPrefersDark());
            Mode = dark ? "dark" : "light";
            IsDark = dark;

            if (IsDark)
            {
                Bg = Color.FromArgb(15, 18, 23);
                Sidebar = Color.FromArgb(20, 25, 32);
                Card = Color.FromArgb(26, 32, 40);
                CardAlt = Color.FromArgb(34, 42, 53);
                CardHover = Color.FromArgb(42, 51, 64);
                Border = Color.FromArgb(43, 52, 64);
                Ink = Color.FromArgb(237, 241, 247);
                Muted = Color.FromArgb(152, 164, 179);
                Faint = Muted;
                Accent = Color.FromArgb(109, 155, 255);
                AccentHover = Color.FromArgb(138, 180, 255);
                AccentDown = Color.FromArgb(79, 127, 232);
                AccentInk = Color.FromArgb(11, 15, 20);
                AccentDim = Color.FromArgb(23, 36, 60);
                Danger = Color.FromArgb(255, 155, 146);
                DangerDim = Color.FromArgb(58, 29, 28);
                Warn = Color.FromArgb(242, 192, 107);
                WarnDim = Color.FromArgb(58, 44, 23);
                Hero = Color.FromArgb(30, 41, 59);
                HeroText = Color.FromArgb(245, 248, 252);
                HeroMuted = Color.FromArgb(170, 183, 200);
                HeroFaint = HeroMuted;
                HeroLine = Color.FromArgb(51, 65, 85);
                HeroGhost = Color.FromArgb(41, 53, 72);
                HeroGhostHover = Color.FromArgb(53, 68, 92);
                HeroAccent = Color.FromArgb(138, 180, 255);
                HeroWarn = Color.FromArgb(242, 192, 107);
                HeroDanger = Color.FromArgb(255, 155, 146);
                Thumb = Color.FromArgb(237, 241, 247);
                ThumbChecked = Color.FromArgb(11, 15, 20);
                Dash = Color.FromArgb(58, 69, 83);
                FocusRing = Color.FromArgb(138, 180, 255);
            }
            else
            {
                Bg = Color.FromArgb(242, 244, 247);
                Sidebar = Color.FromArgb(248, 249, 251);
                Card = Color.FromArgb(255, 255, 255);
                CardAlt = Color.FromArgb(238, 241, 245);
                CardHover = Color.FromArgb(231, 235, 241);
                Border = Color.FromArgb(228, 231, 236);
                Ink = Color.FromArgb(17, 24, 39);
                Muted = Color.FromArgb(85, 96, 110);
                Faint = Muted;
                Accent = Color.FromArgb(37, 99, 235);
                AccentHover = Color.FromArgb(29, 78, 216);
                AccentDown = Color.FromArgb(30, 64, 175);
                AccentInk = Color.FromArgb(255, 255, 255);
                AccentDim = Color.FromArgb(234, 240, 254);
                Danger = Color.FromArgb(180, 35, 24);
                DangerDim = Color.FromArgb(254, 243, 242);
                Warn = Color.FromArgb(181, 71, 8);
                WarnDim = Color.FromArgb(255, 244, 229);
                Hero = Color.FromArgb(15, 23, 42);
                HeroText = Color.FromArgb(248, 250, 252);
                HeroMuted = Color.FromArgb(169, 182, 200);
                HeroFaint = HeroMuted;
                HeroLine = Color.FromArgb(38, 48, 67);
                HeroGhost = Color.FromArgb(32, 43, 62);
                HeroGhostHover = Color.FromArgb(42, 55, 80);
                HeroAccent = Color.FromArgb(138, 180, 255);
                HeroWarn = Color.FromArgb(242, 192, 107);
                HeroDanger = Color.FromArgb(255, 155, 146);
                Thumb = Color.FromArgb(255, 255, 255);
                ThumbChecked = Color.FromArgb(255, 255, 255);
                Dash = Color.FromArgb(201, 208, 218);
                FocusRing = Color.FromArgb(37, 99, 235);
            }

            Canvas = Bg;
            Text = Ink;
            BorderSoft = Border;
        }

        /// <summary>Reads the Windows app theme; 0 means dark, 1 means light.</summary>
        private static bool SystemPrefersDark()
        {
            try
            {
                object value = Registry.GetValue(
                    @"HKEY_CURRENT_USER\Software\Microsoft\Windows\CurrentVersion\Themes\Personalize",
                    "AppsUseLightTheme", 1);
                if (value is int) return (int)value == 0;
                string text = value == null ? "" : value.ToString();
                return text == "0";
            }
            catch (Exception error)
            {
                LogStore.Shared.Append("theme: cannot read AppsUseLightTheme: " + Errors.Describe(error));
                return false;
            }
        }

        /// <summary>Rounded rectangle path for fills and borders.</summary>
        public static GraphicsPath Round(Rectangle rect, int radius)
        {
            return Round(new RectangleF(rect.X, rect.Y, rect.Width, rect.Height), radius);
        }

        /// <summary>Rounded rectangle path, float variant used for hairlines.</summary>
        public static GraphicsPath Round(RectangleF rect, float radius)
        {
            GraphicsPath path = new GraphicsPath();
            float diameter = Math.Max(1f, Math.Min(radius * 2f, Math.Min(rect.Width, rect.Height)));
            RectangleF arc = new RectangleF(rect.X, rect.Y, diameter, diameter);
            path.AddArc(arc, 180, 90);
            arc.X = rect.Right - diameter;
            path.AddArc(arc, 270, 90);
            arc.Y = rect.Bottom - diameter;
            path.AddArc(arc, 0, 90);
            arc.X = rect.X;
            path.AddArc(arc, 90, 90);
            path.CloseFigure();
            return path;
        }

        public static Color Blend(Color a, Color b, float amount)
        {
            if (amount < 0f) amount = 0f;
            if (amount > 1f) amount = 1f;
            return Color.FromArgb(
                (int)(a.A + (b.A - a.A) * amount),
                (int)(a.R + (b.R - a.R) * amount),
                (int)(a.G + (b.G - a.G) * amount),
                (int)(a.B + (b.B - a.B) * amount));
        }

        /// <summary>Standard card label; the caller owns placement.</summary>
        public static Label MakeLabel(string text, Font font, Color color, Color surface, int x, int y, int width, int height)
        {
            Label label = new Label();
            label.Text = text;
            label.Font = font;
            label.ForeColor = color;
            label.BackColor = surface;
            label.UseMnemonic = false;
            label.AutoSize = false;
            label.Location = new Point(x, y);
            label.Size = new Size(width, height);
            label.TextAlign = ContentAlignment.MiddleLeft;
            return label;
        }

        /// <summary>Sentence-case section label, never tiny uppercase.</summary>
        public static Label Section(string text, Color surface, int x, int y, int width)
        {
            return MakeLabel(text, H3, Ink, surface, x, y, width, 24);
        }

        /// <summary>Divider line drawn as a 1px control.</summary>
        public static Control Divider(Color surface, int x, int y, int width)
        {
            DividerLine line = new DividerLine();
            line.Surface = surface;
            line.LineColor = Theme.Border;
            line.Location = new Point(x, y);
            line.Size = new Size(width, 1);
            return line;
        }

        /// <summary>2px rounded focus ring for custom controls.</summary>
        public static void DrawFocus(Graphics g, Rectangle bounds, int radius)
        {
            if (bounds.Width < 8 || bounds.Height < 8) return;
            RectangleF inset = new RectangleF(bounds.X + 2f, bounds.Y + 2f, bounds.Width - 4f, bounds.Height - 4f);
            using (GraphicsPath path = Round(inset, Math.Max(2, radius - 2)))
            using (Pen pen = new Pen(FocusRing, 2f))
            {
                g.DrawPath(pen, path);
            }
        }
    }

    /// <summary>Crisp 1px horizontal rule.</summary>
    internal sealed class DividerLine : Control
    {
        public Color Surface = Theme.Card;
        public Color LineColor = Theme.Border;

        public DividerLine()
        {
            SetStyle(ControlStyles.UserPaint
                | ControlStyles.AllPaintingInWmPaint
                | ControlStyles.OptimizedDoubleBuffer
                | ControlStyles.ResizeRedraw, true);
            TabStop = false;
        }

        protected override void OnPaint(PaintEventArgs e)
        {
            using (SolidBrush back = new SolidBrush(Surface))
            {
                e.Graphics.FillRectangle(back, ClientRectangle);
            }
            using (Pen pen = new Pen(LineColor))
            {
                e.Graphics.DrawLine(pen, 0, 0, Width, 0);
            }
        }
    }

    /// <summary>Text helpers that avoid the fuzzy GDI+ label defaults.</summary>
    internal static class Txt
    {
        public const TextFormatFlags Left =
            TextFormatFlags.Left | TextFormatFlags.NoPadding | TextFormatFlags.SingleLine | TextFormatFlags.NoPrefix;
        public const TextFormatFlags LeftCenter =
            TextFormatFlags.Left | TextFormatFlags.VerticalCenter | TextFormatFlags.NoPadding | TextFormatFlags.SingleLine | TextFormatFlags.NoPrefix;
        public const TextFormatFlags Center =
            TextFormatFlags.HorizontalCenter | TextFormatFlags.VerticalCenter | TextFormatFlags.NoPadding | TextFormatFlags.NoPrefix | TextFormatFlags.WordBreak;
        public const TextFormatFlags CenterSingle =
            TextFormatFlags.HorizontalCenter | TextFormatFlags.VerticalCenter | TextFormatFlags.NoPadding | TextFormatFlags.SingleLine | TextFormatFlags.NoPrefix;
        public const TextFormatFlags RightCenter =
            TextFormatFlags.Right | TextFormatFlags.VerticalCenter | TextFormatFlags.NoPadding | TextFormatFlags.SingleLine | TextFormatFlags.NoPrefix;
        public const TextFormatFlags Wrap =
            TextFormatFlags.Left | TextFormatFlags.Top | TextFormatFlags.WordBreak | TextFormatFlags.NoPadding | TextFormatFlags.NoPrefix;

        public static void Draw(Graphics g, string text, Font font, Color color, int x, int y)
        {
            if (text == null) return;
            TextRenderer.DrawText(g, text, font, new Rectangle(x, y, 2000, 60), color, Left);
        }

        public static void Draw(Graphics g, string text, Font font, Color color, Rectangle bounds, TextFormatFlags flags)
        {
            if (text == null) return;
            TextRenderer.DrawText(g, text, font, bounds, color, flags);
        }

        public static int Width(Graphics g, string text, Font font)
        {
            if (string.IsNullOrEmpty(text)) return 0;
            return TextRenderer.MeasureText(g, text, font, new Size(8000, 200),
                TextFormatFlags.NoPadding | TextFormatFlags.SingleLine | TextFormatFlags.NoPrefix).Width;
        }
    }

    /// <summary>Line-art icon set drawn on a 24x24 grid.</summary>
    internal enum Glyph
    {
        None,
        Home,
        Devices,
        Files,
        Gear,
        Refresh,
        Folder,
        Upload,
        Download,
        Link,
        Code,
        Check,
        Close,
        Minus,
        ChevronDown,
        ChevronRight,
        Shield,
        Clock,
        Alert,
        Search,
        Trash,
        Power,
        Plus,
        Send,
        Sun,
        Moon
    }

    /// <summary>Draws the icon set with consistent stroke weight and round caps.</summary>
    internal static class Icons
    {
        public static void Draw(Graphics g, Glyph glyph, RectangleF bounds, Color color, float weight)
        {
            if (glyph == Glyph.None) return;
            float s = Math.Min(bounds.Width, bounds.Height) / 24f;
            float stroke = Math.Max(1.2f, weight * s);
            SmoothingMode oldMode = g.SmoothingMode;
            g.SmoothingMode = SmoothingMode.AntiAlias;
            using (Pen pen = new Pen(color, stroke))
            {
                pen.StartCap = LineCap.Round;
                pen.EndCap = LineCap.Round;
                pen.LineJoin = LineJoin.Round;
                using (SolidBrush brush = new SolidBrush(color))
                {
                    DrawGlyph(g, glyph, bounds, s, pen, brush);
                }
            }
            g.SmoothingMode = oldMode;
        }

        private static PointF P(RectangleF b, float s, float x, float y)
        {
            return new PointF(b.X + x * s, b.Y + y * s);
        }

        private static void DrawGlyph(Graphics g, Glyph glyph, RectangleF b, float s, Pen pen, SolidBrush brush)
        {
            switch (glyph)
            {
                case Glyph.Home:
                    g.DrawLines(pen, new PointF[] {
                        P(b, s, 3f, 11f), P(b, s, 12f, 3.5f), P(b, s, 21f, 11f) });
                    g.DrawLines(pen, new PointF[] {
                        P(b, s, 5.5f, 9.5f), P(b, s, 5.5f, 20.5f), P(b, s, 18.5f, 20.5f), P(b, s, 18.5f, 9.5f) });
                    g.DrawLines(pen, new PointF[] {
                        P(b, s, 10f, 20.5f), P(b, s, 10f, 14.5f), P(b, s, 14f, 14.5f), P(b, s, 14f, 20.5f) });
                    break;
                case Glyph.Devices:
                    using (GraphicsPath path = Theme.Round(new RectangleF(b.X + 2.5f * s, b.Y + 4f * s, 19f * s, 12.5f * s), 2f * s))
                    {
                        g.DrawPath(pen, path);
                    }
                    g.DrawLine(pen, P(b, s, 12f, 16.5f), P(b, s, 12f, 20f));
                    g.DrawLine(pen, P(b, s, 8.5f, 20.5f), P(b, s, 15.5f, 20.5f));
                    break;
                case Glyph.Files:
                    g.DrawLines(pen, new PointF[] {
                        P(b, s, 3f, 19.5f), P(b, s, 3f, 6.5f), P(b, s, 9.5f, 6.5f), P(b, s, 12f, 9.5f),
                        P(b, s, 21f, 9.5f), P(b, s, 21f, 19.5f), P(b, s, 3f, 19.5f) });
                    break;
                case Glyph.Gear:
                    g.DrawEllipse(pen, b.X + 8.5f * s, b.Y + 8.5f * s, 7f * s, 7f * s);
                    for (int i = 0; i < 8; i++)
                    {
                        double angle = i * Math.PI / 4.0;
                        float x1 = 12f + (float)Math.Cos(angle) * 7.2f;
                        float y1 = 12f + (float)Math.Sin(angle) * 7.2f;
                        float x2 = 12f + (float)Math.Cos(angle) * 9.6f;
                        float y2 = 12f + (float)Math.Sin(angle) * 9.6f;
                        g.DrawLine(pen, P(b, s, x1, y1), P(b, s, x2, y2));
                    }
                    break;
                case Glyph.Refresh:
                    g.DrawArc(pen, b.X + 4f * s, b.Y + 4f * s, 16f * s, 16f * s, -55f, 285f);
                    g.DrawLines(pen, new PointF[] {
                        P(b, s, 16.5f, 2.5f), P(b, s, 20f, 5.5f), P(b, s, 16.5f, 8f) });
                    break;
                case Glyph.Folder:
                    g.DrawLines(pen, new PointF[] {
                        P(b, s, 3f, 19f), P(b, s, 3f, 6.5f), P(b, s, 9.5f, 6.5f), P(b, s, 12f, 9.5f),
                        P(b, s, 21f, 9.5f), P(b, s, 21f, 19f), P(b, s, 3f, 19f) });
                    g.DrawLine(pen, P(b, s, 3f, 12.5f), P(b, s, 21f, 12.5f));
                    break;
                case Glyph.Upload:
                    g.DrawLine(pen, P(b, s, 12f, 16f), P(b, s, 12f, 4.5f));
                    g.DrawLines(pen, new PointF[] {
                        P(b, s, 7f, 9.5f), P(b, s, 12f, 4.5f), P(b, s, 17f, 9.5f) });
                    g.DrawLines(pen, new PointF[] {
                        P(b, s, 4.5f, 15.5f), P(b, s, 4.5f, 20f), P(b, s, 19.5f, 20f), P(b, s, 19.5f, 15.5f) });
                    break;
                case Glyph.Download:
                    g.DrawLine(pen, P(b, s, 12f, 4.5f), P(b, s, 12f, 16f));
                    g.DrawLines(pen, new PointF[] {
                        P(b, s, 7f, 11f), P(b, s, 12f, 16f), P(b, s, 17f, 11f) });
                    g.DrawLines(pen, new PointF[] {
                        P(b, s, 4.5f, 15.5f), P(b, s, 4.5f, 20f), P(b, s, 19.5f, 20f), P(b, s, 19.5f, 15.5f) });
                    break;
                case Glyph.Link:
                    g.DrawArc(pen, b.X + 2.5f * s, b.Y + 8f * s, 11f * s, 11f * s, 195f, 230f);
                    g.DrawArc(pen, b.X + 10.5f * s, b.Y + 5f * s, 11f * s, 11f * s, 15f, 230f);
                    g.DrawLine(pen, P(b, s, 9.5f, 14.5f), P(b, s, 14.5f, 9.5f));
                    break;
                case Glyph.Code:
                    g.DrawLines(pen, new PointF[] {
                        P(b, s, 9f, 6.5f), P(b, s, 3.5f, 12f), P(b, s, 9f, 17.5f) });
                    g.DrawLines(pen, new PointF[] {
                        P(b, s, 15f, 6.5f), P(b, s, 20.5f, 12f), P(b, s, 15f, 17.5f) });
                    break;
                case Glyph.Check:
                    g.DrawLines(pen, new PointF[] {
                        P(b, s, 4.5f, 12.5f), P(b, s, 9.5f, 17.5f), P(b, s, 19.5f, 6.5f) });
                    break;
                case Glyph.Close:
                    g.DrawLine(pen, P(b, s, 6f, 6f), P(b, s, 18f, 18f));
                    g.DrawLine(pen, P(b, s, 18f, 6f), P(b, s, 6f, 18f));
                    break;
                case Glyph.Minus:
                    g.DrawLine(pen, P(b, s, 5.5f, 12f), P(b, s, 18.5f, 12f));
                    break;
                case Glyph.ChevronDown:
                    g.DrawLines(pen, new PointF[] {
                        P(b, s, 6.5f, 9.5f), P(b, s, 12f, 15f), P(b, s, 17.5f, 9.5f) });
                    break;
                case Glyph.ChevronRight:
                    g.DrawLines(pen, new PointF[] {
                        P(b, s, 9.5f, 6.5f), P(b, s, 15f, 12f), P(b, s, 9.5f, 17.5f) });
                    break;
                case Glyph.Shield:
                    g.DrawLines(pen, new PointF[] {
                        P(b, s, 12f, 3f), P(b, s, 20f, 6f), P(b, s, 20f, 11.5f),
                        P(b, s, 18f, 16f), P(b, s, 12f, 20.5f), P(b, s, 6f, 16f),
                        P(b, s, 4f, 11.5f), P(b, s, 4f, 6f), P(b, s, 12f, 3f) });
                    break;
                case Glyph.Clock:
                    g.DrawEllipse(pen, b.X + 3.5f * s, b.Y + 3.5f * s, 17f * s, 17f * s);
                    g.DrawLine(pen, P(b, s, 12f, 7f), P(b, s, 12f, 12f));
                    g.DrawLine(pen, P(b, s, 12f, 12f), P(b, s, 16f, 14f));
                    break;
                case Glyph.Alert:
                    g.DrawLines(pen, new PointF[] {
                        P(b, s, 12f, 3.5f), P(b, s, 21f, 20f), P(b, s, 3f, 20f), P(b, s, 12f, 3.5f) });
                    g.DrawLine(pen, P(b, s, 12f, 9f), P(b, s, 12f, 14f));
                    g.FillEllipse(brush, b.X + 11.1f * s, b.Y + 16.2f * s, 1.9f * s, 1.9f * s);
                    break;
                case Glyph.Search:
                    g.DrawEllipse(pen, b.X + 3.5f * s, b.Y + 3.5f * s, 12.5f * s, 12.5f * s);
                    g.DrawLine(pen, P(b, s, 15f, 15f), P(b, s, 20.5f, 20.5f));
                    break;
                case Glyph.Trash:
                    g.DrawLine(pen, P(b, s, 3.5f, 6.5f), P(b, s, 20.5f, 6.5f));
                    g.DrawLines(pen, new PointF[] {
                        P(b, s, 5.5f, 6.5f), P(b, s, 6.5f, 20.5f), P(b, s, 17.5f, 20.5f), P(b, s, 18.5f, 6.5f) });
                    g.DrawLines(pen, new PointF[] {
                        P(b, s, 9f, 6.5f), P(b, s, 9f, 3.5f), P(b, s, 15f, 3.5f), P(b, s, 15f, 6.5f) });
                    break;
                case Glyph.Power:
                    g.DrawArc(pen, b.X + 5f * s, b.Y + 5f * s, 14f * s, 14f * s, 120f, 300f);
                    g.DrawLine(pen, P(b, s, 12f, 3.5f), P(b, s, 12f, 11f));
                    break;
                case Glyph.Plus:
                    g.DrawLine(pen, P(b, s, 12f, 5.5f), P(b, s, 12f, 18.5f));
                    g.DrawLine(pen, P(b, s, 5.5f, 12f), P(b, s, 18.5f, 12f));
                    break;
                case Glyph.Send:
                    g.DrawLines(pen, new PointF[] {
                        P(b, s, 3.5f, 12f), P(b, s, 20.5f, 4.5f), P(b, s, 14.5f, 20.5f),
                        P(b, s, 11f, 13.5f), P(b, s, 3.5f, 12f) });
                    g.DrawLine(pen, P(b, s, 11f, 13.5f), P(b, s, 20.5f, 4.5f));
                    break;
                case Glyph.Sun:
                    g.DrawEllipse(pen, b.X + 8f * s, b.Y + 8f * s, 8f * s, 8f * s);
                    for (int i = 0; i < 8; i++)
                    {
                        double angle = i * Math.PI / 4.0;
                        float x1 = 12f + (float)Math.Cos(angle) * 6.2f;
                        float y1 = 12f + (float)Math.Sin(angle) * 6.2f;
                        float x2 = 12f + (float)Math.Cos(angle) * 9.2f;
                        float y2 = 12f + (float)Math.Sin(angle) * 9.2f;
                        g.DrawLine(pen, P(b, s, x1, y1), P(b, s, x2, y2));
                    }
                    break;
                case Glyph.Moon:
                    g.DrawArc(pen, b.X + 4f * s, b.Y + 3f * s, 16f * s, 18f * s, 70f, 220f);
                    g.DrawArc(pen, b.X + 9f * s, b.Y + 5f * s, 12f * s, 14f * s, 165f, 120f);
                    break;
            }
        }
    }

    /// <summary>Flat rounded card: tone step by default, optional hairline for inputs.</summary>
    internal class RoundedPanel : Panel
    {
        public int Radius = Theme.CardRadius;
        public Color Fill = Theme.Card;
        public Color BorderColor = Theme.Border;
        private Color surfaceColor = Theme.Bg;
        public Color SurfaceColor
        {
            get { return surfaceColor; }
            set { surfaceColor = value; BackColor = value; Invalidate(); }
        }
        public bool DrawBorder;

        public RoundedPanel()
        {
            SetStyle(ControlStyles.UserPaint
                | ControlStyles.AllPaintingInWmPaint
                | ControlStyles.OptimizedDoubleBuffer
                | ControlStyles.ResizeRedraw, true);
            BackColor = SurfaceColor;
        }

        protected override void OnPaintBackground(PaintEventArgs e)
        {
            if (Width <= 0 || Height <= 0) return;
            // Compose the card on an opaque SurfaceColor buffer. Painting the
            // rounded path directly on the window can let the AA edge blend
            // with black in the live DWM path, producing dark corner ticks.
            using (Bitmap buffer = new Bitmap(Width, Height, PixelFormat.Format32bppPArgb))
            {
                using (Graphics bg = Graphics.FromImage(buffer))
                {
                    bg.Clear(SurfaceColor);
                    bg.SmoothingMode = SmoothingMode.AntiAlias;
                    RectangleF fillRect = new RectangleF(-1f, -1f, Width + 2f, Height + 2f);
                    using (GraphicsPath path = Theme.Round(fillRect, Radius))
                    using (SolidBrush brush = new SolidBrush(Fill))
                    {
                        bg.FillPath(brush, path);
                    }
                    if (DrawBorder)
                    {
                        RectangleF borderRect = new RectangleF(0.5f, 0.5f, Width - 1f, Height - 1f);
                        using (GraphicsPath path = Theme.Round(borderRect, Radius))
                        using (Pen pen = new Pen(BorderColor))
                        {
                            bg.DrawPath(pen, path);
                        }
                    }
                }
                e.Graphics.DrawImageUnscaled(buffer, 0, 0);
            }
        }
    }

    /// <summary>Button kinds: one accent primary per screen, everything else quiet.</summary>
    internal enum ButtonKind
    {
        Primary,
        Secondary,
        Ghost,
        Danger,
        Quiet,
        OnInk
    }

    /// <summary>Custom-painted rounded button with hover, pressed, disabled and focus states.</summary>
    internal sealed class RoundedButton : Control
    {
        public ButtonKind Kind = ButtonKind.Secondary;
        public int Radius = Theme.ButtonRadius;
        private Color surfaceColor = Theme.Card;
        public Color SurfaceColor
        {
            get { return surfaceColor; }
            set { surfaceColor = value; BackColor = value; Invalidate(); }
        }
        public Color TextColor = Color.Empty;
        public Glyph Icon = Glyph.None;
        private bool hover;
        private bool down;

        public RoundedButton()
        {
            SetStyle(ControlStyles.UserPaint
                | ControlStyles.AllPaintingInWmPaint
                | ControlStyles.OptimizedDoubleBuffer
                | ControlStyles.ResizeRedraw, true);
            SetStyle(ControlStyles.Selectable, true);
            Cursor = Cursors.Hand;
            TabStop = true;
            Font = Theme.BodyBold;
            Size = new Size(140, 40);
            BackColor = SurfaceColor;
        }

        protected override void OnMouseEnter(EventArgs e)
        {
            hover = true;
            Invalidate();
            base.OnMouseEnter(e);
        }

        protected override void OnMouseLeave(EventArgs e)
        {
            hover = false;
            down = false;
            Invalidate();
            base.OnMouseLeave(e);
        }

        protected override void OnMouseDown(MouseEventArgs e)
        {
            if (e.Button == MouseButtons.Left)
            {
                down = true;
                Focus();
                Invalidate();
            }
            base.OnMouseDown(e);
        }

        protected override void OnMouseUp(MouseEventArgs e)
        {
            down = false;
            Invalidate();
            base.OnMouseUp(e);
        }

        protected override void OnEnabledChanged(EventArgs e)
        {
            Invalidate();
            base.OnEnabledChanged(e);
        }

        protected override void OnTextChanged(EventArgs e)
        {
            Invalidate();
            base.OnTextChanged(e);
        }

        protected override void OnGotFocus(EventArgs e)
        {
            Invalidate();
            base.OnGotFocus(e);
        }

        protected override void OnLostFocus(EventArgs e)
        {
            Invalidate();
            base.OnLostFocus(e);
        }

        protected override void OnKeyDown(KeyEventArgs e)
        {
            if (e.KeyCode == Keys.Enter || e.KeyCode == Keys.Space)
            {
                e.Handled = true;
                e.SuppressKeyPress = true;
                OnClick(EventArgs.Empty);
            }
            base.OnKeyDown(e);
        }

        protected override void OnPaint(PaintEventArgs e)
        {
            Graphics g = e.Graphics;
            g.SmoothingMode = SmoothingMode.AntiAlias;
            using (SolidBrush surface = new SolidBrush(SurfaceColor))
            {
                g.FillRectangle(surface, ClientRectangle);
            }

            Color fill;
            Color text;
            Color border = Color.Empty;
            if (!Enabled)
            {
                fill = Kind == ButtonKind.OnInk ? Theme.HeroGhost : Theme.CardAlt;
                text = Kind == ButtonKind.OnInk ? Theme.HeroMuted : Theme.Muted;
            }
            else if (Kind == ButtonKind.Primary)
            {
                fill = down ? Theme.AccentDown : (hover ? Theme.AccentHover : Theme.Accent);
                text = Theme.AccentInk;
            }
            else if (Kind == ButtonKind.Danger)
            {
                fill = down ? Theme.Blend(Theme.DangerDim, Theme.Danger, 0.22f)
                    : (hover ? Theme.DangerDim : SurfaceColor);
                text = Theme.Danger;
            }
            else if (Kind == ButtonKind.OnInk)
            {
                fill = down ? Theme.Blend(Theme.HeroGhost, Theme.Bg, 0.22f)
                    : (hover ? Theme.HeroGhostHover : Theme.HeroGhost);
                text = Theme.HeroText;
            }
            else if (Kind == ButtonKind.Ghost || Kind == ButtonKind.Quiet)
            {
                fill = down ? Theme.CardHover : (hover ? Theme.CardAlt : SurfaceColor);
                text = hover || down ? Theme.Ink : Theme.Muted;
            }
            else
            {
                fill = down ? Theme.CardHover : (hover ? Theme.CardAlt : Theme.Card);
                text = Theme.Ink;
                border = Theme.Border;
            }
            if (Enabled && !TextColor.IsEmpty) text = TextColor;

            RectangleF rect = new RectangleF(0.5f, 0.5f, Width - 1f, Height - 1f);
            using (GraphicsPath path = Theme.Round(rect, Radius))
            {
                using (SolidBrush brush = new SolidBrush(fill))
                {
                    g.FillPath(brush, path);
                }
                if (!border.IsEmpty)
                {
                    using (Pen pen = new Pen(border))
                    {
                        g.DrawPath(pen, path);
                    }
                }
            }

            int iconSize = 16;
            int gap = Icon == Glyph.None ? 0 : 8;
            int textWidth = Txt.Width(g, Text, Font);
            int total = (Icon == Glyph.None ? 0 : iconSize + gap) + textWidth;
            int startX = Math.Max(12, (Width - total) / 2);
            int offset = down ? 1 : 0;
            if (Icon != Glyph.None)
            {
                Icons.Draw(g, Icon, new RectangleF(startX, (Height - iconSize) / 2f + offset, iconSize, iconSize), text, 1.8f);
                startX += iconSize + gap;
            }
            Txt.Draw(g, Text, Font, text,
                new Rectangle(startX, offset, Math.Max(4, Width - startX - 8), Height), Txt.LeftCenter);

            if (Focused && Enabled)
            {
                Theme.DrawFocus(g, ClientRectangle, Radius);
            }
        }
    }

    /// <summary>Sidebar entry: plain text, accent-dim field and 3px rail when active.</summary>
    internal sealed class NavItem : Control
    {
        public Glyph Icon = Glyph.Home;
        public bool Selected;
        private Color surfaceColor = Theme.Sidebar;
        public Color SurfaceColor
        {
            get { return surfaceColor; }
            set { surfaceColor = value; BackColor = value; Invalidate(); }
        }
        private bool hover;

        public NavItem()
        {
            SetStyle(ControlStyles.UserPaint
                | ControlStyles.AllPaintingInWmPaint
                | ControlStyles.OptimizedDoubleBuffer
                | ControlStyles.ResizeRedraw, true);
            SetStyle(ControlStyles.Selectable, true);
            Cursor = Cursors.Hand;
            TabStop = true;
            Font = Theme.Body;
            Height = 44;
            BackColor = SurfaceColor;
        }

        protected override void OnMouseEnter(EventArgs e)
        {
            hover = true;
            Invalidate();
            base.OnMouseEnter(e);
        }

        protected override void OnMouseLeave(EventArgs e)
        {
            hover = false;
            Invalidate();
            base.OnMouseLeave(e);
        }

        protected override void OnMouseDown(MouseEventArgs e)
        {
            if (e.Button == MouseButtons.Left) Focus();
            base.OnMouseDown(e);
        }

        protected override void OnGotFocus(EventArgs e)
        {
            Invalidate();
            base.OnGotFocus(e);
        }

        protected override void OnLostFocus(EventArgs e)
        {
            Invalidate();
            base.OnLostFocus(e);
        }

        protected override void OnKeyDown(KeyEventArgs e)
        {
            if (e.KeyCode == Keys.Enter || e.KeyCode == Keys.Space)
            {
                e.Handled = true;
                e.SuppressKeyPress = true;
                OnClick(EventArgs.Empty);
            }
            base.OnKeyDown(e);
        }

        protected override void OnPaint(PaintEventArgs e)
        {
            Graphics g = e.Graphics;
            g.SmoothingMode = SmoothingMode.AntiAlias;
            using (SolidBrush surface = new SolidBrush(SurfaceColor))
            {
                g.FillRectangle(surface, ClientRectangle);
            }

            Color fill = Selected ? Theme.AccentDim : (hover ? Theme.CardAlt : SurfaceColor);
            if (Selected || hover)
            {
                using (GraphicsPath path = Theme.Round(new Rectangle(1, 1, Width - 2, Height - 2), Theme.ButtonRadius))
                using (SolidBrush brush = new SolidBrush(fill))
                {
                    g.FillPath(brush, path);
                }
            }
            if (Selected)
            {
                using (GraphicsPath rail = Theme.Round(new RectangleF(1f, (Height - 18) / 2f, 3f, 18f), 2))
                using (SolidBrush brush = new SolidBrush(Theme.Accent))
                {
                    g.FillPath(brush, rail);
                }
            }
            Icons.Draw(g, Icon, new RectangleF(12, (Height - 18) / 2f, 18, 18),
                Selected ? Theme.Accent : (hover ? Theme.Ink : Theme.Muted), 1.7f);
            Txt.Draw(g, Text, Selected ? Theme.BodyBold : Theme.Body,
                Selected ? Theme.Ink : (hover ? Theme.Ink : Theme.Muted),
                new Rectangle(40, 0, Width - 48, Height), Txt.LeftCenter);

            if (Focused)
            {
                Theme.DrawFocus(g, ClientRectangle, Theme.ButtonRadius);
            }
        }
    }

    /// <summary>Switch with hover, pressed (via check), disabled and focus states.</summary>
    internal sealed class Toggle : Control
    {
        private Color surfaceColor = Theme.Card;
        public Color SurfaceColor
        {
            get { return surfaceColor; }
            set { surfaceColor = value; BackColor = value; Invalidate(); }
        }
        private bool isChecked;
        private bool hover;
        private bool down;

        public event EventHandler CheckedChanged;

        public Toggle()
        {
            SetStyle(ControlStyles.UserPaint
                | ControlStyles.AllPaintingInWmPaint
                | ControlStyles.OptimizedDoubleBuffer
                | ControlStyles.ResizeRedraw, true);
            SetStyle(ControlStyles.Selectable, true);
            Cursor = Cursors.Hand;
            TabStop = true;
            Size = new Size(44, 24);
            BackColor = SurfaceColor;
        }

        public bool Checked
        {
            get { return isChecked; }
            set
            {
                if (isChecked == value) return;
                isChecked = value;
                Invalidate();
                if (CheckedChanged != null) CheckedChanged(this, EventArgs.Empty);
            }
        }

        protected override void OnClick(EventArgs e)
        {
            if (Enabled) Checked = !Checked;
            base.OnClick(e);
        }

        protected override void OnMouseEnter(EventArgs e)
        {
            hover = true;
            Invalidate();
            base.OnMouseEnter(e);
        }

        protected override void OnMouseLeave(EventArgs e)
        {
            hover = false;
            down = false;
            Invalidate();
            base.OnMouseLeave(e);
        }

        protected override void OnMouseDown(MouseEventArgs e)
        {
            if (e.Button == MouseButtons.Left)
            {
                down = true;
                Focus();
                Invalidate();
            }
            base.OnMouseDown(e);
        }

        protected override void OnMouseUp(MouseEventArgs e)
        {
            down = false;
            Invalidate();
            base.OnMouseUp(e);
        }

        protected override void OnGotFocus(EventArgs e)
        {
            Invalidate();
            base.OnGotFocus(e);
        }

        protected override void OnLostFocus(EventArgs e)
        {
            Invalidate();
            base.OnLostFocus(e);
        }

        protected override void OnKeyDown(KeyEventArgs e)
        {
            if (e.KeyCode == Keys.Space)
            {
                e.Handled = true;
                e.SuppressKeyPress = true;
                OnClick(EventArgs.Empty);
            }
            base.OnKeyDown(e);
        }

        protected override void OnPaint(PaintEventArgs e)
        {
            Graphics g = e.Graphics;
            g.SmoothingMode = SmoothingMode.AntiAlias;
            using (SolidBrush surface = new SolidBrush(SurfaceColor))
            {
                g.FillRectangle(surface, ClientRectangle);
            }
            RectangleF track = new RectangleF(0.5f, 1.5f, Width - 1f, Height - 3f);
            Color trackColor;
            if (!Enabled) trackColor = Theme.CardHover;
            else if (isChecked) trackColor = down ? Theme.AccentDown : (hover ? Theme.AccentHover : Theme.Accent);
            else trackColor = hover ? Theme.CardHover : Theme.CardAlt;
            using (GraphicsPath path = Theme.Round(track, (Height - 3f) / 2f))
            using (SolidBrush brush = new SolidBrush(trackColor))
            {
                g.FillPath(brush, path);
            }
            float knob = Height - 10f;
            float x = isChecked ? Width - knob - 5f : 5f;
            Color knobColor = !Enabled ? Theme.Muted : (isChecked ? Theme.ThumbChecked : Theme.Thumb);
            using (SolidBrush knobBrush = new SolidBrush(knobColor))
            {
                g.FillEllipse(knobBrush, x, 5f, knob, knob);
            }
            if (Focused)
            {
                Theme.DrawFocus(g, ClientRectangle, Height / 2);
            }
        }
    }

    /// <summary>Segmented control: card-alt track, card thumb, ink label.</summary>
    internal sealed class Segmented : Control
    {
        private Color surfaceColor = Theme.Card;
        public Color SurfaceColor
        {
            get { return surfaceColor; }
            set { surfaceColor = value; BackColor = value; Invalidate(); }
        }
        public string[] Items = new string[0];
        public int SelectedIndex;
        public int Radius = Theme.InputRadius;
        private int hoverIndex = -1;

        public event EventHandler SelectionChanged;

        public Segmented()
        {
            SetStyle(ControlStyles.UserPaint
                | ControlStyles.AllPaintingInWmPaint
                | ControlStyles.OptimizedDoubleBuffer
                | ControlStyles.ResizeRedraw, true);
            SetStyle(ControlStyles.Selectable, true);
            Cursor = Cursors.Hand;
            TabStop = true;
            Font = Theme.SmallBold;
            Height = 36;
            BackColor = SurfaceColor;
        }

        public void SetSelected(int index, bool raise)
        {
            if (index < 0 || index >= Items.Length) index = 0;
            if (SelectedIndex == index) return;
            SelectedIndex = index;
            Invalidate();
            if (raise && SelectionChanged != null) SelectionChanged(this, EventArgs.Empty);
        }

        private int HitTest(Point point)
        {
            if (Items.Length == 0) return -1;
            int inner = Width - 6;
            int step = inner / Items.Length;
            if (step <= 0) return -1;
            int x = point.X - 3;
            if (x < 0) return 0;
            int start = 0;
            for (int i = 0; i < Items.Length; i++)
            {
                int width = i == Items.Length - 1 ? inner - step * (Items.Length - 1) : step;
                if (x < start + width) return i;
                start += width;
            }
            return Items.Length - 1;
        }

        protected override void OnMouseMove(MouseEventArgs e)
        {
            int index = HitTest(e.Location);
            if (index != hoverIndex)
            {
                hoverIndex = index;
                Invalidate();
            }
            base.OnMouseMove(e);
        }

        protected override void OnMouseLeave(EventArgs e)
        {
            hoverIndex = -1;
            Invalidate();
            base.OnMouseLeave(e);
        }

        protected override void OnMouseDown(MouseEventArgs e)
        {
            if (e.Button == MouseButtons.Left) Focus();
            base.OnMouseDown(e);
        }

        protected override void OnMouseUp(MouseEventArgs e)
        {
            if (e.Button == MouseButtons.Left && Enabled)
            {
                int index = HitTest(e.Location);
                if (index >= 0 && index != SelectedIndex)
                {
                    SetSelected(index, true);
                }
            }
            base.OnMouseUp(e);
        }

        protected override void OnGotFocus(EventArgs e)
        {
            Invalidate();
            base.OnGotFocus(e);
        }

        protected override void OnLostFocus(EventArgs e)
        {
            Invalidate();
            base.OnLostFocus(e);
        }

        protected override void OnKeyDown(KeyEventArgs e)
        {
            if (Items.Length == 0) return;
            if (e.KeyCode == Keys.Left || e.KeyCode == Keys.Up)
            {
                int next = SelectedIndex - 1;
                if (next < 0) next = Items.Length - 1;
                SetSelected(next, true);
                e.Handled = true;
            }
            else if (e.KeyCode == Keys.Right || e.KeyCode == Keys.Down)
            {
                int next = SelectedIndex + 1;
                if (next >= Items.Length) next = 0;
                SetSelected(next, true);
                e.Handled = true;
            }
            base.OnKeyDown(e);
        }

        protected override void OnPaint(PaintEventArgs e)
        {
            Graphics g = e.Graphics;
            g.SmoothingMode = SmoothingMode.AntiAlias;
            using (SolidBrush surface = new SolidBrush(SurfaceColor))
            {
                g.FillRectangle(surface, ClientRectangle);
            }
            using (GraphicsPath track = Theme.Round(new RectangleF(0.5f, 0.5f, Width - 1f, Height - 1f), Radius))
            using (SolidBrush brush = new SolidBrush(Enabled ? Theme.CardAlt : Theme.Blend(Theme.CardAlt, Theme.Ink, 0.04f)))
            {
                g.FillPath(brush, track);
            }
            if (Items.Length == 0) return;
            int inner = Width - 6;
            int step = inner / Items.Length;
            int start = 0;
            for (int i = 0; i < Items.Length; i++)
            {
                int segmentWidth = i == Items.Length - 1 ? inner - step * (Items.Length - 1) : step;
                Rectangle segment = new Rectangle(3 + start, 3, segmentWidth, Height - 6);
                start += segmentWidth;
                bool selected = i == SelectedIndex;
                if (selected)
                {
                    RectangleF thumb = new RectangleF(segment.X + 0.5f, segment.Y + 0.5f, segment.Width - 1f, segment.Height - 1f);
                    using (GraphicsPath path = Theme.Round(thumb, Math.Max(2, Radius - 2)))
                    {
                        using (SolidBrush brush = new SolidBrush(Enabled ? Theme.Card : Theme.Blend(Theme.CardAlt, Theme.Ink, 0.10f)))
                        {
                            g.FillPath(brush, path);
                        }
                        using (Pen pen = new Pen(Theme.Border))
                        {
                            g.DrawPath(pen, path);
                        }
                    }
                }
                else if (i == hoverIndex && Enabled)
                {
                    using (GraphicsPath path = Theme.Round(segment, Math.Max(2, Radius - 2)))
                    using (SolidBrush brush = new SolidBrush(Theme.CardHover))
                    {
                        g.FillPath(brush, path);
                    }
                }
                Color color = !Enabled ? Theme.Muted : (selected ? Theme.Ink : Theme.Muted);
                Font font = selected && Enabled ? Theme.SmallBold : Theme.Small;
                Txt.Draw(g, Items[i], font, color, segment, Txt.CenterSingle);
            }
            if (Focused)
            {
                Theme.DrawFocus(g, ClientRectangle, Radius);
            }
        }
    }

    /// <summary>Slim rounded progress track.</summary>
    internal sealed class TandemProgress : Control
    {
        private Color surfaceColor = Theme.Card;
        public Color SurfaceColor
        {
            get { return surfaceColor; }
            set { surfaceColor = value; BackColor = value; Invalidate(); }
        }
        public Color TrackColor = Theme.CardAlt;
        public Color FillColor = Theme.Accent;
        private float value;

        public TandemProgress()
        {
            SetStyle(ControlStyles.UserPaint
                | ControlStyles.AllPaintingInWmPaint
                | ControlStyles.OptimizedDoubleBuffer
                | ControlStyles.ResizeRedraw, true);
            SetStyle(ControlStyles.Selectable, false);
            TabStop = false;
            Height = 6;
            BackColor = SurfaceColor;
        }

        /// <summary>0..100.</summary>
        public float Value
        {
            get { return value; }
            set
            {
                float next = value;
                if (next < 0f) next = 0f;
                if (next > 100f) next = 100f;
                if (Math.Abs(this.value - next) < 0.05f) return;
                this.value = next;
                Invalidate();
            }
        }

        protected override void OnPaint(PaintEventArgs e)
        {
            Graphics g = e.Graphics;
            g.SmoothingMode = SmoothingMode.AntiAlias;
            using (SolidBrush surface = new SolidBrush(SurfaceColor))
            {
                g.FillRectangle(surface, ClientRectangle);
            }
            RectangleF track = new RectangleF(0, (Height - 5f) / 2f, Width, 5f);
            using (GraphicsPath path = Theme.Round(track, 2.5f))
            using (SolidBrush brush = new SolidBrush(TrackColor))
            {
                g.FillPath(brush, path);
            }
            float width = Math.Max(0f, Width * (value / 100f));
            if (width < 1f) return;
            if (width < 5f) width = 5f;
            RectangleF fillRect = new RectangleF(0, (Height - 5f) / 2f, width, 5f);
            using (GraphicsPath path = Theme.Round(fillRect, 2.5f))
            using (SolidBrush brush = new SolidBrush(FillColor))
            {
                g.FillPath(brush, path);
            }
        }
    }

    /// <summary>Small status pill with text and an optional dot; flat fill, no border.</summary>
    internal sealed class Pill : Control
    {
        private Color surfaceColor = Theme.Card;
        public Color SurfaceColor
        {
            get { return surfaceColor; }
            set { surfaceColor = value; BackColor = value; Invalidate(); }
        }
        public Color FillColor = Theme.AccentDim;
        public Color TextColor = Theme.Accent;
        public Color BorderColor = Color.Empty;
        public bool ShowDot = true;

        public Pill()
        {
            SetStyle(ControlStyles.UserPaint
                | ControlStyles.AllPaintingInWmPaint
                | ControlStyles.OptimizedDoubleBuffer
                | ControlStyles.ResizeRedraw, true);
            SetStyle(ControlStyles.Selectable, false);
            TabStop = false;
            Font = Theme.MetaBold;
            Height = 24;
            Cursor = Cursors.Default;
            BackColor = SurfaceColor;
        }

        protected override void OnPaint(PaintEventArgs e)
        {
            Graphics g = e.Graphics;
            g.SmoothingMode = SmoothingMode.AntiAlias;
            using (SolidBrush surface = new SolidBrush(SurfaceColor))
            {
                g.FillRectangle(surface, ClientRectangle);
            }
            RectangleF rect = new RectangleF(0.5f, 0.5f, Width - 1f, Height - 1f);
            using (GraphicsPath path = Theme.Round(rect, Height / 2f))
            {
                using (SolidBrush brush = new SolidBrush(FillColor))
                {
                    g.FillPath(brush, path);
                }
                if (!BorderColor.IsEmpty)
                {
                    using (Pen pen = new Pen(BorderColor))
                    {
                        g.DrawPath(pen, path);
                    }
                }
            }
            int x = 10;
            if (ShowDot)
            {
                using (SolidBrush dot = new SolidBrush(TextColor))
                {
                    g.FillEllipse(dot, x, Height / 2f - 2.5f, 5f, 5f);
                }
                x += 10;
            }
            Txt.Draw(g, Text, Font, TextColor, new Rectangle(x, 0, Width - x - 10, Height), Txt.LeftCenter);
        }
    }

    /// <summary>Custom checkbox mark; the label is a separate Label.</summary>
    internal sealed class CheckBoxMark : Control
    {
        private Color surfaceColor = Theme.Card;
        public Color SurfaceColor
        {
            get { return surfaceColor; }
            set { surfaceColor = value; BackColor = value; Invalidate(); }
        }
        private bool isChecked;
        private bool hover;
        private bool down;

        public event EventHandler CheckedChanged;

        public CheckBoxMark()
        {
            SetStyle(ControlStyles.UserPaint
                | ControlStyles.AllPaintingInWmPaint
                | ControlStyles.OptimizedDoubleBuffer
                | ControlStyles.ResizeRedraw, true);
            SetStyle(ControlStyles.Selectable, true);
            Cursor = Cursors.Hand;
            TabStop = true;
            Size = new Size(20, 20);
            BackColor = SurfaceColor;
        }

        public bool Checked
        {
            get { return isChecked; }
            set
            {
                if (isChecked == value) return;
                isChecked = value;
                Invalidate();
                if (CheckedChanged != null) CheckedChanged(this, EventArgs.Empty);
            }
        }

        protected override void OnClick(EventArgs e)
        {
            if (Enabled) Checked = !Checked;
            base.OnClick(e);
        }

        protected override void OnMouseEnter(EventArgs e)
        {
            hover = true;
            Invalidate();
            base.OnMouseEnter(e);
        }

        protected override void OnMouseLeave(EventArgs e)
        {
            hover = false;
            down = false;
            Invalidate();
            base.OnMouseLeave(e);
        }

        protected override void OnMouseDown(MouseEventArgs e)
        {
            if (e.Button == MouseButtons.Left)
            {
                down = true;
                Focus();
                Invalidate();
            }
            base.OnMouseDown(e);
        }

        protected override void OnMouseUp(MouseEventArgs e)
        {
            down = false;
            Invalidate();
            base.OnMouseUp(e);
        }

        protected override void OnGotFocus(EventArgs e)
        {
            Invalidate();
            base.OnGotFocus(e);
        }

        protected override void OnLostFocus(EventArgs e)
        {
            Invalidate();
            base.OnLostFocus(e);
        }

        protected override void OnKeyDown(KeyEventArgs e)
        {
            if (e.KeyCode == Keys.Space)
            {
                e.Handled = true;
                e.SuppressKeyPress = true;
                OnClick(EventArgs.Empty);
            }
            base.OnKeyDown(e);
        }

        protected override void OnPaint(PaintEventArgs e)
        {
            Graphics g = e.Graphics;
            g.SmoothingMode = SmoothingMode.AntiAlias;
            using (SolidBrush surface = new SolidBrush(SurfaceColor))
            {
                g.FillRectangle(surface, ClientRectangle);
            }
            RectangleF rect = new RectangleF(0.5f, 0.5f, Width - 1f, Height - 1f);
            using (GraphicsPath path = Theme.Round(rect, 6))
            {
                if (isChecked)
                {
                    Color fill = !Enabled ? Theme.CardHover : (down ? Theme.AccentDown : (hover ? Theme.AccentHover : Theme.Accent));
                    using (SolidBrush brush = new SolidBrush(fill))
                    {
                        g.FillPath(brush, path);
                    }
                }
                else
                {
                    Color fill = !Enabled ? Theme.CardHover : (hover || down ? Theme.CardHover : Theme.CardAlt);
                    using (SolidBrush brush = new SolidBrush(fill))
                    {
                        g.FillPath(brush, path);
                    }
                }
            }
            if (isChecked)
            {
                Icons.Draw(g, Glyph.Check, new RectangleF(4, 4, Width - 8, Height - 8),
                    Enabled ? Theme.AccentInk : Theme.Muted, 2.4f);
            }
            if (Focused)
            {
                Theme.DrawFocus(g, ClientRectangle, 6);
            }
        }
    }

    /// <summary>Rounded text input: a borderless TextBox inside a painted shell.</summary>
    internal sealed class Field : RoundedPanel
    {
        public TextBox Box;
        private Label placeholderLabel;
        private string placeholder = "";

        public Field()
        {
            Radius = Theme.InputRadius;
            Fill = Theme.CardAlt;
            BorderColor = Theme.Border;
            SurfaceColor = Theme.Card;
            DrawBorder = false;
            Height = 40;
            Box = new TextBox();
            Box.BorderStyle = BorderStyle.None;
            Box.BackColor = Theme.CardAlt;
            Box.ForeColor = Theme.Ink;
            Box.Font = Theme.Body;
            Box.Location = new Point(12, 10);
            Box.Width = 100;
            Controls.Add(Box);

            placeholderLabel = new Label();
            placeholderLabel.AutoSize = false;
            placeholderLabel.UseMnemonic = false;
            placeholderLabel.BackColor = Theme.CardAlt;
            placeholderLabel.ForeColor = Theme.Muted;
            placeholderLabel.Font = Theme.Body;
            placeholderLabel.TextAlign = ContentAlignment.MiddleLeft;
            placeholderLabel.Height = 20;
            placeholderLabel.Location = new Point(13, 10);
            placeholderLabel.Visible = false;
            placeholderLabel.Cursor = Cursors.IBeam;
            placeholderLabel.Click += delegate { Box.Focus(); };
            Controls.Add(placeholderLabel);
            placeholderLabel.BringToFront();

            Box.TextChanged += delegate { UpdatePlaceholder(); };
            Box.GotFocus += delegate { UpdatePlaceholder(); Invalidate(); };
            Box.LostFocus += delegate { UpdatePlaceholder(); Invalidate(); };
            Click += delegate { Box.Focus(); };
        }

        /// <summary>Grey hint shown while the field is empty and unfocused.</summary>
        public string Placeholder
        {
            get { return placeholder; }
            set
            {
                placeholder = value == null ? "" : value;
                placeholderLabel.Text = placeholder;
                UpdatePlaceholder();
            }
        }

        private void UpdatePlaceholder()
        {
            if (placeholderLabel == null) return;
            placeholderLabel.Visible = placeholder.Length > 0 && !Box.Focused && Box.TextLength == 0;
            Invalidate();
        }

        protected override void OnResize(EventArgs e)
        {
            base.OnResize(e);
            if (Box != null)
            {
                Box.Width = Math.Max(10, Width - 24);
                Box.Top = Math.Max(6, (Height - Box.Height) / 2 - 1);
                if (placeholderLabel != null)
                {
                    placeholderLabel.Left = Box.Left + 1;
                    placeholderLabel.Top = Box.Top;
                    placeholderLabel.Width = Box.Width;
                }
            }
        }

        protected override void OnPaintBackground(PaintEventArgs e)
        {
            base.OnPaintBackground(e);
            if (!Box.Focused) return;
            using (GraphicsPath path = Theme.Round(new RectangleF(1f, 1f, Width - 2f, Height - 2f), Radius))
            using (Pen pen = new Pen(Theme.FocusRing, 2f))
            {
                e.Graphics.DrawPath(pen, path);
            }
        }

        protected override void OnGotFocus(EventArgs e)
        {
            base.OnGotFocus(e);
            if (Box != null) Box.Focus();
        }
    }

    /// <summary>Window control glyph button (minimise / close).</summary>
    internal sealed class WindowButton : Control
    {
        public Glyph Icon = Glyph.Minus;
        public bool CloseStyle;
        private bool hover;
        private bool down;

        public WindowButton()
        {
            SetStyle(ControlStyles.UserPaint
                | ControlStyles.AllPaintingInWmPaint
                | ControlStyles.OptimizedDoubleBuffer
                | ControlStyles.ResizeRedraw, true);
            SetStyle(ControlStyles.Selectable, true);
            Cursor = Cursors.Hand;
            TabStop = true;
            Size = new Size(38, 30);
            BackColor = Theme.Sidebar;
        }

        protected override void OnMouseEnter(EventArgs e)
        {
            hover = true;
            Invalidate();
            base.OnMouseEnter(e);
        }

        protected override void OnMouseLeave(EventArgs e)
        {
            hover = false;
            down = false;
            Invalidate();
            base.OnMouseLeave(e);
        }

        protected override void OnMouseDown(MouseEventArgs e)
        {
            if (e.Button == MouseButtons.Left)
            {
                down = true;
                Focus();
                Invalidate();
            }
            base.OnMouseDown(e);
        }

        protected override void OnMouseUp(MouseEventArgs e)
        {
            down = false;
            Invalidate();
            base.OnMouseUp(e);
        }

        protected override void OnGotFocus(EventArgs e)
        {
            Invalidate();
            base.OnGotFocus(e);
        }

        protected override void OnLostFocus(EventArgs e)
        {
            Invalidate();
            base.OnLostFocus(e);
        }

        protected override void OnKeyDown(KeyEventArgs e)
        {
            if (e.KeyCode == Keys.Enter || e.KeyCode == Keys.Space)
            {
                e.Handled = true;
                e.SuppressKeyPress = true;
                OnClick(EventArgs.Empty);
            }
            base.OnKeyDown(e);
        }

        protected override void OnPaint(PaintEventArgs e)
        {
            Graphics g = e.Graphics;
            g.SmoothingMode = SmoothingMode.AntiAlias;
            using (SolidBrush surface = new SolidBrush(Theme.Sidebar))
            {
                g.FillRectangle(surface, ClientRectangle);
            }
            if (hover || down)
            {
                Color fill = CloseStyle ? Theme.Danger : Theme.CardAlt;
                if (down) fill = CloseStyle ? Theme.Blend(Theme.Danger, Theme.Ink, 0.1f) : Theme.CardHover;
                using (GraphicsPath path = Theme.Round(new RectangleF(3, 3, Width - 6, Height - 6), 8))
                using (SolidBrush brush = new SolidBrush(fill))
                {
                    g.FillPath(brush, path);
                }
            }
            Color color = hover && CloseStyle ? Theme.AccentInk : (hover ? Theme.Ink : Theme.Muted);
            Icons.Draw(g, Icon, new RectangleF(Width / 2f - 5.5f, Height / 2f - 5.5f, 11, 11), color, 1.7f);
            if (Focused)
            {
                Theme.DrawFocus(g, new Rectangle(3, 3, Width - 6, Height - 6), 8);
            }
        }
    }

    /// <summary>Tandem mark: two interlocking screens with a cobalt node between them.</summary>
    internal sealed class LogoPanel : Control
    {
        public LogoPanel()
        {
            SetStyle(ControlStyles.UserPaint
                | ControlStyles.AllPaintingInWmPaint
                | ControlStyles.OptimizedDoubleBuffer
                | ControlStyles.ResizeRedraw, true);
            BackColor = Theme.Sidebar;
            Size = new Size(28, 28);
        }

        protected override void OnPaint(PaintEventArgs e)
        {
            Graphics g = e.Graphics;
            g.SmoothingMode = SmoothingMode.AntiAlias;
            using (SolidBrush surface = new SolidBrush(BackColor))
            {
                g.FillRectangle(surface, ClientRectangle);
            }
            float w = Math.Max(18f, Width - 2f);
            float h = Math.Max(18f, Height - 2f);
            float radius = h * 0.26f;
            RectangleF left = new RectangleF(1f, 1f, w * 0.58f, h * 0.82f);
            RectangleF right = new RectangleF(w * 0.40f + 1f, h * 0.18f - 1f, w * 0.58f, h * 0.82f);
            using (GraphicsPath path = Theme.Round(left, radius))
            using (Pen pen = new Pen(Theme.Accent, Math.Max(1.6f, w / 14f)))
            {
                g.DrawPath(pen, path);
            }
            using (GraphicsPath path = Theme.Round(right, radius))
            using (Pen pen = new Pen(Theme.Ink, Math.Max(1.6f, w / 14f)))
            {
                g.DrawPath(pen, path);
            }
            using (SolidBrush dot = new SolidBrush(Theme.Accent))
            {
                g.FillEllipse(dot, w * 0.42f, h * 0.42f, w * 0.16f, w * 0.16f);
            }
        }
    }

    /// <summary>Bare line-art glyph with no circular tile, for tight chrome rows.</summary>
    internal sealed class IconView : Control
    {
        public Glyph Icon = Glyph.None;
        private Color surfaceColor = Theme.Sidebar;
        public Color SurfaceColor
        {
            get { return surfaceColor; }
            set { surfaceColor = value; BackColor = value; Invalidate(); }
        }
        public Color IconColor = Theme.Muted;
        public float Weight = 1.7f;

        public IconView()
        {
            SetStyle(ControlStyles.UserPaint
                | ControlStyles.AllPaintingInWmPaint
                | ControlStyles.OptimizedDoubleBuffer
                | ControlStyles.ResizeRedraw, true);
            SetStyle(ControlStyles.Selectable, false);
            TabStop = false;
            Size = new Size(16, 16);
            BackColor = SurfaceColor;
        }

        protected override void OnPaint(PaintEventArgs e)
        {
            Graphics g = e.Graphics;
            g.SmoothingMode = SmoothingMode.AntiAlias;
            using (SolidBrush surface = new SolidBrush(SurfaceColor))
            {
                g.FillRectangle(surface, ClientRectangle);
            }
            Icons.Draw(g, Icon, new RectangleF(0, 0, Width, Height), IconColor, Weight);
        }
    }

    /// <summary>Round icon tile used for devices, transfers and empty states.</summary>
    internal sealed class IconBadge : Control
    {
        public Glyph Icon = Glyph.Devices;
        private Color surfaceColor = Theme.Card;
        public Color SurfaceColor
        {
            get { return surfaceColor; }
            set { surfaceColor = value; BackColor = value; Invalidate(); }
        }
        public Color FillColor = Theme.AccentDim;
        public Color IconColor = Theme.Accent;
        public float Weight = 1.8f;

        public IconBadge()
        {
            SetStyle(ControlStyles.UserPaint
                | ControlStyles.AllPaintingInWmPaint
                | ControlStyles.OptimizedDoubleBuffer
                | ControlStyles.ResizeRedraw, true);
            SetStyle(ControlStyles.Selectable, false);
            TabStop = false;
            Size = new Size(36, 36);
            BackColor = SurfaceColor;
        }

        protected override void OnPaint(PaintEventArgs e)
        {
            Graphics g = e.Graphics;
            g.SmoothingMode = SmoothingMode.AntiAlias;
            using (SolidBrush surface = new SolidBrush(SurfaceColor))
            {
                g.FillRectangle(surface, ClientRectangle);
            }
            using (SolidBrush fill = new SolidBrush(FillColor))
            {
                g.FillEllipse(fill, 0, 0, Width - 1, Height - 1);
            }
            float inset = Math.Max(6f, Width * 0.28f);
            Icons.Draw(g, Icon, new RectangleF(inset, inset, Width - inset * 2f, Height - inset * 2f), IconColor, Weight);
        }
    }

    /// <summary>Compact metric column: value, unit on the same baseline, caption below.</summary>
    internal sealed class Metric : Control
    {
        private Color surfaceColor = Theme.Card;
        public Color SurfaceColor
        {
            get { return surfaceColor; }
            set { surfaceColor = value; BackColor = value; Invalidate(); }
        }
        public Color ValueColor = Theme.Ink;
        public Color CaptionColor = Theme.Muted;
        private string valueText = "—";
        private string unitText = "";
        private string captionText = "";

        public Metric()
        {
            SetStyle(ControlStyles.UserPaint
                | ControlStyles.AllPaintingInWmPaint
                | ControlStyles.OptimizedDoubleBuffer
                | ControlStyles.ResizeRedraw, true);
            SetStyle(ControlStyles.Selectable, false);
            TabStop = false;
            Height = 72;
            BackColor = SurfaceColor;
        }

        public string Value
        {
            get { return valueText; }
            set { valueText = value == null ? "" : value; Invalidate(); }
        }

        public string UnitText
        {
            get { return unitText; }
            set { unitText = value == null ? "" : value; Invalidate(); }
        }

        public string Caption
        {
            get { return captionText; }
            set { captionText = value == null ? "" : value; Invalidate(); }
        }

        protected override void OnPaint(PaintEventArgs e)
        {
            Graphics g = e.Graphics;
            g.SmoothingMode = SmoothingMode.AntiAlias;
            using (SolidBrush surface = new SolidBrush(SurfaceColor))
            {
                g.FillRectangle(surface, ClientRectangle);
            }
            int valueWidth = Txt.Width(g, valueText, Theme.StatValue);
            Txt.Draw(g, valueText, Theme.StatValue, ValueColor,
                new Rectangle(0, 0, Math.Max(20, valueWidth + 2), 32), Txt.LeftCenter);
            if (!string.IsNullOrEmpty(unitText))
            {
                Txt.Draw(g, unitText, Theme.Unit, Theme.Muted,
                    new Rectangle(valueWidth + 4, 12, Math.Max(20, Width - valueWidth - 4), 22), Txt.LeftCenter);
            }
            Txt.Draw(g, captionText, Theme.Meta, CaptionColor,
                new Rectangle(0, 36, Width, 16), Txt.LeftCenter);
        }
    }

    /// <summary>Flat status dot; no glow or halo.</summary>
    internal sealed class StatusDot : Control
    {
        private Color surface = Theme.Card;
        /// <summary>Backdrop under the dot. Also updates <see cref="Control.BackColor"/>
        /// so the control's own 1 px edge can never show a stale colour.</summary>
        public Color SurfaceColor
        {
            get { return surface; }
            set
            {
                surface = value;
                BackColor = value;
                Invalidate();
            }
        }
        public Color DotColor = Theme.Muted;

        public StatusDot()
        {
            SetStyle(ControlStyles.UserPaint
                | ControlStyles.AllPaintingInWmPaint
                | ControlStyles.OptimizedDoubleBuffer
                | ControlStyles.ResizeRedraw, true);
            SetStyle(ControlStyles.Selectable, false);
            TabStop = false;
            Size = new Size(14, 14);
            BackColor = surface;
        }

        protected override void OnPaint(PaintEventArgs e)
        {
            Graphics g = e.Graphics;
            g.SmoothingMode = SmoothingMode.AntiAlias;
            // Overdraw by 1 px so the control's outer edge is always surface,
            // never a stale BackColor (the dot sits on the dark hero).
            using (SolidBrush surfaceBrush = new SolidBrush(SurfaceColor))
            {
                g.FillRectangle(surfaceBrush, -1, -1, Width + 2, Height + 2);
            }
            float size = Math.Min(Width, Height);
            float dot = size * 0.52f;
            using (SolidBrush brush = new SolidBrush(DotColor))
            {
                g.FillEllipse(brush, (size - dot) / 2f, (size - dot) / 2f, dot, dot);
            }
        }
    }

    /// <summary>Large dashed drop target used on the Files screen.</summary>
    internal sealed class DropZone : RoundedPanel
    {
        public bool Dragging;
        public Color DashColor = Theme.Dash;

        public DropZone()
        {
            Radius = Theme.HeroRadius;
            Fill = Theme.Card;
            SurfaceColor = Theme.Bg;
            DrawBorder = false;
        }

        public void SetDragging(bool value)
        {
            if (Dragging == value) return;
            Dragging = value;
            Fill = value ? Theme.AccentDim : Theme.Card;
            DashColor = value ? Theme.Accent : Theme.Dash;
            Invalidate();
        }

        protected override void OnPaint(PaintEventArgs e)
        {
            base.OnPaint(e);
            Graphics g = e.Graphics;
            g.SmoothingMode = SmoothingMode.AntiAlias;
            RectangleF inner = new RectangleF(2f, 2f, Width - 4f, Height - 4f);
            using (GraphicsPath path = Theme.Round(inner, Radius - 2))
            using (Pen pen = new Pen(Dragging ? Theme.Accent : DashColor, 1.5f))
            {
                pen.DashStyle = DashStyle.Dash;
                pen.DashPattern = new float[] { 3f, 3f };
                g.DrawPath(pen, path);
            }
        }
    }
}
