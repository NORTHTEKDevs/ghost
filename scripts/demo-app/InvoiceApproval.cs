// The README demo's target: a small invoice-approval form with large type, so
// the recorded frames read at phone width. scripts/demo-capture.mjs compiles it
// with the C# compiler that ships with Windows (.NET Framework 4.x) and has
// Ghost launch it on a hidden desktop. It holds no data of its own: the invoice
// number is whatever Ghost types, and nothing is saved.
//
//   csc /nologo /target:winexe /out:InvoiceApproval.exe InvoiceApproval.cs
//   InvoiceApproval.exe [--scale 1.4]   (every size times the factor)
using System;
using System.Drawing;
using System.Runtime.InteropServices;
using System.Windows.Forms;

static class InvoiceApproval
{
    [DllImport("user32.dll")]
    static extern bool SetProcessDPIAware();

    static readonly Color Ink = Color.FromArgb(0x1f, 0x23, 0x28);
    static readonly Color Muted = Color.FromArgb(0x59, 0x63, 0x6e);
    static readonly Color Accent = Color.FromArgb(0x0c, 0x7a, 0x5f); // Ghost mint #5ce6c0, darkened for white text

    static float scale = 1f;
    static int S(int v) { return (int)Math.Round(v * scale); }
    static float F(float v) { return v * scale; }

    [STAThread]
    static void Main(string[] args)
    {
        for (int i = 0; i + 1 < args.Length; i++)
            if (args[i] == "--scale") float.TryParse(args[i + 1], System.Globalization.NumberStyles.Float, System.Globalization.CultureInfo.InvariantCulture, out scale);
        if (scale < 0.5f || scale > 4f) scale = 1f;
        SetProcessDPIAware();
        Application.EnableVisualStyles();
        Application.SetCompatibleTextRenderingDefault(false);

        const string Title = "Invoice approval";
        var form = new Form
        {
            Text = Title,
            ClientSize = new Size(S(640), S(392)),
            FormBorderStyle = FormBorderStyle.FixedSingle,
            MaximizeBox = false,
            BackColor = Color.White,
            Font = new Font("Segoe UI", F(20f), GraphicsUnit.Pixel),
            StartPosition = FormStartPosition.Manual,
            Location = new Point(S(80), S(80)),
        };

        Func<string, int, int, float, FontStyle, Color, Label> label = (text, x, y, size, style, color) =>
        {
            var l = new Label
            {
                Text = text, Location = new Point(S(x), S(y)), AutoSize = true,
                Font = new Font("Segoe UI", F(size), style, GraphicsUnit.Pixel), ForeColor = color,
            };
            form.Controls.Add(l);
            return l;
        };
        label("Invoice approval", 32, 24, 34f, FontStyle.Bold, Ink);
        label("Accounts payable", 34, 72, 20f, FontStyle.Regular, Muted);

        label("Invoice", 34, 130, 24f, FontStyle.Regular, Muted);
        var invoice = new TextBox
        {
            Location = new Point(S(180), S(124)), Width = S(420),
            Font = new Font("Segoe UI", F(28f), GraphicsUnit.Pixel), AccessibleName = "Invoice",
        };
        form.Controls.Add(invoice);

        label("Amount", 34, 196, 24f, FontStyle.Regular, Muted);
        label("$1,240.00", 180, 190, 30f, FontStyle.Bold, Ink);

        label("Status", 34, 252, 24f, FontStyle.Regular, Muted);
        var status = new TextBox
        {
            Location = new Point(S(182), S(248)), Width = S(418), ReadOnly = true, TabStop = false,
            BorderStyle = BorderStyle.None, BackColor = Color.White, ForeColor = Muted,
            Font = new Font("Segoe UI", F(30f), FontStyle.Bold, GraphicsUnit.Pixel),
            Text = "Pending", AccessibleName = "Status",
        };
        form.Controls.Add(status);

        var approve = new Button
        {
            Text = "Approve", Location = new Point(S(180), S(310)), Size = new Size(S(200), S(56)),
            FlatStyle = FlatStyle.Flat, BackColor = Accent, ForeColor = Color.White,
            Font = new Font("Segoe UI", F(24f), FontStyle.Bold, GraphicsUnit.Pixel),
        };
        approve.FlatAppearance.BorderSize = 0;
        var close = new Button
        {
            Text = "Close", Location = new Point(S(400), S(310)), Size = new Size(S(200), S(56)),
            Font = new Font("Segoe UI", F(24f), GraphicsUnit.Pixel),
        };
        form.Controls.Add(approve);
        form.Controls.Add(close);

        approve.Click += (s, e) =>
        {
            var number = invoice.Text.Trim();
            if (number.Length == 0)
            {
                status.Text = "Enter an invoice number";
                return;
            }
            status.Text = "Approved";
            status.ForeColor = Accent;
            form.Text = Title + " - " + number + " approved";
        };
        close.Click += (s, e) => form.Close();

        Application.Run(form);
    }
}
