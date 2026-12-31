param($dir, $only)
$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = [Text.Encoding]::UTF8
[Console]::InputEncoding = [Text.Encoding]::UTF8
# 安全检查：只允许在单独的窗口站里运行，否则会改掉用户正在用的剪贴板
Add-Type -Namespace W -Name S -MemberDefinition '[DllImport("user32.dll")] public static extern IntPtr GetProcessWindowStation(); [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern bool GetUserObjectInformationW(IntPtr h, int i, System.Text.StringBuilder b, int n, out int need);'
$sb = New-Object Text.StringBuilder 256; $need = 0
if (-not [W.S]::GetUserObjectInformationW([W.S]::GetProcessWindowStation(), 2, $sb, 512, [ref]$need) -or $sb.ToString() -notlike 'Service-0x*') { "中止  不在隔离环境里：$sb"; exit 1 }
"隔离环境 $sb"
Add-Type -AssemblyName System.Windows.Forms, System.Drawing
$C = [Windows.Forms.Clipboard]
$script:n = 0
function Ask($s) { [Console]::Out.WriteLine($s); [Console]::Out.Flush(); [Console]::In.ReadLine() }
function Recv { $script:n++; Ask "@recv|$($script:n)" }
function Ok($name, $good, $info) { if ($good) { "通过  $name" } else { "失败  $name  $info" } }
function Until($f, $ms = 8000) { $t = [Diagnostics.Stopwatch]::StartNew(); while ($t.ElapsedMilliseconds -lt $ms) { try { $v = & $f; if ($v) { return $v } } catch {}; [Windows.Forms.Application]::DoEvents(); Start-Sleep -Milliseconds 20 }; $null }
function Hash($p) { (Get-FileHash -LiteralPath $p).Hash }
# 模拟反应慢的软件：放上延迟提供的内容后停一会儿（不处理消息），再像 .NET 那样重试 1 秒去落实
Add-Type -Namespace W -Name O -MemberDefinition '[DllImport("ole32.dll")] public static extern int OleSetClipboard([MarshalAs(UnmanagedType.Interface)] System.Runtime.InteropServices.ComTypes.IDataObject o); [DllImport("ole32.dll")] public static extern int OleFlushClipboard(); [DllImport("kernel32.dll")] public static extern void Sleep(int ms);
public static string Slow(object o, int wait) { int r = OleSetClipboard((System.Runtime.InteropServices.ComTypes.IDataObject)o); if (r != 0) return "set " + r.ToString("x"); Sleep(wait); for (int i = 0; i < 10; i++) { r = OleFlushClipboard(); if (r == 0) return "ok " + i; Sleep(100); } return "flush " + r.ToString("x"); }'
if ($only -eq 'slow') {
  $null = [Windows.Forms.Application]::OleRequired()
  foreach ($w in 0, 30, 100, 200, 300, 500) {
    $d = New-Object Windows.Forms.DataObject; $d.SetText("慢 $w")
    $t = [Diagnostics.Stopwatch]::StartNew(); $x = [W.O]::Slow($d, $w); $ms = $t.ElapsedMilliseconds; $r = Recv
    Ok "来源软件停顿 $w 毫秒" (($x -like 'ok*') -and ($r -match 'Std\(13\)')) $r
    "      落实 $x，共 $ms 毫秒"
  }
  exit
}
try {
  if (-not $only) {
  # 文字
  $C::SetText("你好 world 😀`r`n第二行"); $r = Recv
  Ok '复制文字' ($r -match 'Std\(13\)') $r
  $null = Ask "@send|$n"
  $C::SetText('干扰'); $null = Recv
  $null = Ask "@send|1"
  $t = Until { $x = $C::GetText(); if ($x -like '你好*') { $x } }
  Ok '粘贴文字' ($t -eq "你好 world 😀`r`n第二行") $t

  # 带格式的文字
  $d = New-Object Windows.Forms.DataObject
  $html = "Version:0.9`r`nStartHTML:00000097`r`nEndHTML:00000170`r`nStartFragment:00000131`r`nEndFragment:00000134`r`n<html><body><!--StartFragment--><b>粗</b><!--EndFragment--></body></html>"
  $d.SetData('HTML Format', $html); $d.SetData('Rich Text Format', '{\rtf1 {\b x}}'); $d.SetText('粗')
  $C::SetDataObject($d, $true); $r = Recv; $k = $n
  Ok '复制网页和 Word 格式' (($r -match 'HTML Format') -and ($r -match 'Rich Text')) $r
  $C::SetText('干扰2'); $null = Recv
  $null = Ask "@send|$k"
  $h = Until { $C::GetData('HTML Format') }; $rt = $C::GetData('Rich Text Format')
  Ok '粘贴网页和 Word 格式' (($h -like '*<b>*') -and ($rt -like '*\b x*')) "$h / $rt"

  # 图片
  $b = New-Object Drawing.Bitmap 1920, 1080
  $g = [Drawing.Graphics]::FromImage($b); $g.Clear([Drawing.Color]::FromArgb(12, 200, 99)); $g.FillRectangle([Drawing.Brushes]::Red, 100, 50, 300, 200); $g.Dispose()
  $C::SetImage($b); $r = Recv; $k = $n
  Ok '复制图片' ($r -match 'Std\((8|17)\)') $r
  $C::SetText('干扰3'); $null = Recv
  $null = Ask "@send|$k"
  $i = Until { $C::GetImage() }
  Ok '粘贴图片' ($i -and $i.Width -eq 1920 -and $i.GetPixel(200, 100).R -eq 255 -and $i.GetPixel(5, 5).G -eq 200) "$i"

  }
  # 文件：对方收到清单
  $src = Join-Path $dir '源'; $null = New-Item -ItemType Directory "$src\子 文件夹\空"
  [IO.File]::WriteAllText("$src\子 文件夹\说明.txt", '内容'); $by = New-Object byte[] 5000000; (New-Object Random 1).NextBytes($by); [IO.File]::WriteAllBytes("$src\图.bin", $by)
  $l = New-Object Collections.Specialized.StringCollection; $null = $l.Add("$src\子 文件夹"); $null = $l.Add("$src\图.bin")
  $C::SetFileDropList($l); $r = Recv
  Ok '复制文件和文件夹' (($r -match '说明.txt=6') -and ($r -match '图.bin=5000000') -and ($r -match '空=0')) $r

  $shell = New-Object -ComObject Shell.Application
  function Paste($to) { $null = New-Item -ItemType Directory -Force $to; $shell.NameSpace($to).Self.InvokeVerb('paste') }
  # 小文件：传好后是真实路径
  $null = Ask "@files|$src\子 文件夹*$src\图.bin"
  $f = Until { if ($C::ContainsFileDropList()) { $x = $C::GetFileDropList(); if ($x[0] -notlike "$src*") { $x } } }
  Ok '小文件变成真实路径' ($f.Count -eq 2) "$f"
  Paste "$dir\贴1"
  $ok = Until { (Test-Path "$dir\贴1\图.bin") -and (Hash "$dir\贴1\图.bin") -eq (Hash "$src\图.bin") }
  Ok '资源管理器粘贴小文件' ($ok -and (Test-Path "$dir\贴1\子 文件夹\空") -and [IO.File]::ReadAllText("$dir\贴1\子 文件夹\说明.txt") -eq '内容') (Get-ChildItem "$dir\贴1" -Recurse | Out-String)

  # 大文件：粘贴时才传
  $big = "$src\大.bin"; $fs = [IO.File]::Create($big); $fs.SetLength(230MB); $fs.Position = 229MB; $fs.Write($by, 0, 900000); $fs.Close()
  $null = Ask "@files|$big"
  $null = Until { $C::GetDataObject().GetFormats() -contains 'FileGroupDescriptorW' }
  Ok '大文件不预先下载' (-not $C::ContainsFileDropList()) ''
  # 隔离环境里系统不支持粘贴“虚拟文件”（系统自带压缩包也一样），这部分由 tests/shell.rs 覆盖

  # 保密内容不外传
  $d = New-Object Windows.Forms.DataObject; $d.SetText('密码'); $d.SetData('ExcludeClipboardContentFromMonitorProcessing', (New-Object IO.MemoryStream (, [byte[]](1, 0, 0, 0))))
  $C::SetDataObject($d, $true); Start-Sleep -Milliseconds 500
  $C::SetText('公开'); $r = Recv
  Ok '密码管理器的内容不外传' ($r -match '=6$') $r

  # 关闭后撤下还没传的文件
  $null = Ask "@files|$big"
  $null = Until { $C::GetDataObject().GetFormats() -contains 'FileGroupDescriptorW' }
  $null = Ask '@off|'
  Ok '断开后撤下未传的文件' (Until { $C::GetDataObject().GetFormats().Count -eq 0 }) ''
} catch { "失败  脚本出错  $_ $($_.InvocationInfo.PositionMessage)" }
