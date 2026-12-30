// The Windows form that js/desktop.test.ts and `tapify --desktop bench` drive. Form.swift is the same form on macOS.
// Build: C:\Windows\Microsoft.NET\Framework64\v4.0.30319\csc.exe /target:winexe "/out:Tapify Form.exe" Form.cs
using System;
using System.Drawing;
using System.Windows.Forms;

/// Draws itself and tells accessibility nothing it can do, so only clicks reach it.
class Pad : Control {
  protected override void OnPaint(PaintEventArgs e) { e.Graphics.Clear(Color.Teal); }
}

class Form1 : Form {
  readonly TextBox name = new TextBox { Name = "name" }, pin = new TextBox { Name = "pin", UseSystemPasswordChar = true };
  readonly ComboBox bank = new ComboBox { Name = "bank", DropDownStyle = ComboBoxStyle.DropDownList };
  readonly CheckBox agree = new CheckBox { Name = "agree", Text = "Agree" };
  readonly Label result = new Label { Name = "out", Text = "Ready" };
  readonly ListBox rows = new ListBox { Name = "rows" };

  void Add(Control c, int x, int y, int w, int h) { c.SetBounds(x, y + 25, w, h); Controls.Add(c); }

  static int count;

  Form1() {
    count++; Text = count == 1 ? "Tapify Form" : "Tapify Form " + count; ClientSize = new Size(520, 535); StartPosition = FormStartPosition.Manual; Location = new Point(160 + 40 * count, 60 + 40 * count);
    Add(new Label { Text = "Name" }, 20, 20, 80, 20); Add(name, 110, 18, 200, 24);
    Add(new Label { Text = "PIN" }, 20, 55, 80, 20); Add(pin, 110, 53, 200, 24);
    Add(agree, 110, 86, 120, 24);
    bank.Items.AddRange(new object[] { "Alpha", "Beta", "Gamma" }); bank.SelectedIndex = 0; Add(bank, 110, 118, 200, 26);
    var send = new Button { Name = "send", Text = "Send" }; send.Click += Send; Add(send, 110, 155, 90, 30);
    var ask = new Button { Name = "ask", Text = "Ask" };
    ask.Click += (s, e) => result.Text = MessageBox.Show(this, "Really?", "Ask", MessageBoxButtons.YesNo) == DialogResult.Yes ? "Said yes" : "Said no";
    Add(ask, 210, 155, 90, 30);
    Add(result, 20, 200, 480, 20);
    var pad = new Pad(); Add(pad, 340, 20, 160, 160);
    pad.MouseDown += (s, e) => result.Text = e.Button == MouseButtons.Right ? "Pad right" : "Pad " + e.Clicks;
    for (int i = 1; i <= 200; i++) rows.Items.Add("Row " + i);
    rows.SelectedIndexChanged += (s, e) => result.Text = "Chose " + (rows.SelectedIndex + 1); Add(rows, 20, 235, 480, 225);
    // Only here: AppKit's date field is another kind of control.
    var day = new DateTimePicker { Name = "day", Format = DateTimePickerFormat.Short, ShowCheckBox = true, Value = new DateTime(2027, 1, 4) };
    var at = new DateTimePicker { Name = "at", Format = DateTimePickerFormat.Time, ShowUpDown = true, Value = new DateTime(2027, 1, 4, 9, 0, 0) };
    day.ValueChanged += (s, e) => result.Text = day.Checked ? "Day " + day.Value.ToString("yyyy-MM-dd") : "No day";
    at.ValueChanged += (s, e) => result.Text = "At " + at.Value.ToString("HH:mm:ss");
    Add(day, 20, 468, 200, 24); Add(at, 240, 468, 200, 24);
    var bar = new MenuStrip(); var file = new ToolStripMenuItem("File");
    file.DropDownItems.Add(new ToolStripMenuItem("New", null, (s, e) => new Form1().Show(), Keys.Control | Keys.N));
    file.DropDownItems.Add(new ToolStripMenuItem("Stamp", null, (s, e) => result.Text = "Stamped", Keys.Control | Keys.T));
    bar.Items.Add(file); Controls.Add(bar); MainMenuStrip = bar;
  }

  // The answer comes late, as from a server.
  void Send(object s, EventArgs e) {
    var said = "Sent " + name.Text + " to " + bank.Text + (agree.Checked ? " agreed" : "");
    var t = new Timer { Interval = 200 }; t.Tick += (a, b) => { t.Stop(); result.Text = said; }; t.Start();
  }

  [STAThread] static void Main() { Application.EnableVisualStyles(); Application.Run(new Form1()); }
}
