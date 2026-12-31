param($dir)
[Console]::OutputEncoding = [Text.Encoding]::UTF8
Add-Type -AssemblyName System.Windows.Forms, System.Drawing
Add-Type -ReferencedAssemblies System.Windows.Forms, System.Drawing -TypeDefinition @'
using System; using System.Drawing; using System.Windows.Forms;
public class F : Form {
  public F(string t, int x) { Text = t; FormBorderStyle = FormBorderStyle.None; StartPosition = FormStartPosition.Manual; Location = new Point(x, 200); Size = new Size(260, 200); TopMost = true; ShowInTaskbar = false; }
  protected override bool ShowWithoutActivation { get { return true; } }
}
'@
function Say($s) { [Console]::Out.WriteLine($s); [Console]::Out.Flush() }
$a = New-Object F 'mc-drag-src', 200; $b = New-Object F 'mc-drag-dst', 560
$a.BackColor = 'SteelBlue'; $b.BackColor = 'SeaGreen'; $b.AllowDrop = $true
$script:i = 0
$a.Add_MouseDown({
  $script:i++
  $d = New-Object Windows.Forms.DataObject
  switch ($script:i) {
    1 { Say '来源 不拖'; return }
    2 { $d.SetText('拖动的文字 😀') }
    3 { $d.SetData('HTML Format', 'Version:0.9 <a href="https://example.com">x</a>'); $d.SetText('https://example.com/'); $d.SetData('UniformResourceLocatorW', (New-Object IO.MemoryStream (, [Text.Encoding]::Unicode.GetBytes("https://example.com/`0")))) }
    4 { $m = New-Object Drawing.Bitmap 800, 600; $m.SetPixel(3, 4, [Drawing.Color]::Red); $d.SetImage($m) }
    5 { $l = New-Object Collections.Specialized.StringCollection; $null = $l.Add("$dir\夹"); $null = $l.Add("$dir\图.bin"); $d.SetFileDropList($l) }
    6 { $l = New-Object Collections.Specialized.StringCollection; $null = $l.Add("$dir\大.bin"); $d.SetFileDropList($l) }
    7 { $d.SetData('Rich Text Format', '{\rtf1 {\b x}}'); $d.SetText('粗') }
    8 { $l = New-Object Collections.Specialized.StringCollection; $null = $l.Add("$dir\乱.bin"); $d.SetFileDropList($l) }
    9 { $d.SetText('弹窗') }
    default { $d.SetText('撤销') }
  }
  $r = $a.DoDragDrop($d, [Windows.Forms.DragDropEffects]::All)
  Say "来源 $r"
})
$b.Add_DragEnter({ param($s, $e) $e.Effect = 'Copy' })
$b.Add_DragDrop({ param($s, $e)
  $d = $e.Data; $o = @()
  # 模拟放下后弹窗询问：这时用户必须能点击
  if ($d.GetData([string]) -eq '弹窗') { Say '处理中'; $w = [Diagnostics.Stopwatch]::StartNew(); while ($w.ElapsedMilliseconds -lt 800) { [Windows.Forms.Application]::DoEvents(); Start-Sleep -Milliseconds 10 } }
  if ($d.GetDataPresent('FileDrop')) { foreach ($f in $d.GetData('FileDrop')) { $o += if (Test-Path -PathType Container -LiteralPath $f) { "夹:" + (Get-ChildItem -LiteralPath $f -Recurse).Count } else { (Split-Path -Leaf $f) + '=' + (Get-FileHash -LiteralPath $f).Hash } } }
  if ($d.GetDataPresent('UniformResourceLocatorW')) { $o += '链接' }
  if ($d.GetDataPresent('FileGroupDescriptorW')) { $o += '虚拟文件' }
  if ($d.GetDataPresent('Rich Text Format')) { $o += '格式文字' }
  if ($d.GetDataPresent('HTML Format')) { $o += '网页' }
  if ($d.GetDataPresent([Drawing.Bitmap])) { $m = $d.GetData([Drawing.Bitmap]); $o += "图 $($m.Width)x$($m.Height) $($m.GetPixel(3,4).R)" }
  if ($d.GetDataPresent([string])) { $o += $d.GetData([string]) }
  Say ('放下 ' + ($o -join '|'))
})
$b.Add_Shown({ Say '就绪' })
$t = New-Object Windows.Forms.Timer; $t.Interval = 45000; $t.Add_Tick({ [Windows.Forms.Application]::Exit() }); $t.Start()
$a.Show(); [Windows.Forms.Application]::Run($b)
