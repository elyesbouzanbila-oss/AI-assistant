//! Windows backend.
//!
//! App and window control goes through PowerShell: no FFI bindings to keep in
//! sync with a `windows` crate version, and every action is something you can
//! reproduce by hand in a terminal. Model-supplied text is passed via the
//! `ALFRED_ARG` environment variable, never interpolated into the script, so a
//! prompt injection cannot turn a tool call into arbitrary PowerShell.
//!
//! Input injection uses enigo (`SendInput` under the hood).

use anyhow::{bail, Context, Result};
use std::process::Stdio;

use super::{input, keystroke_target, pointed_window, screenshot, Platform, PlatformFuture};

pub struct WindowsPlatform;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

async fn powershell(script: &str, arg: Option<&str>) -> Result<String> {
    let mut command = tokio::process::Command::new("powershell.exe");
    command
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            script,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    if let Some(arg) = arg {
        command.env("ALFRED_ARG", arg);
    }

    // Keep the console from flashing up on every action.
    #[cfg(windows)]
    {
        command.creation_flags(CREATE_NO_WINDOW);
    }

    let output = command
        .output()
        .await
        .context("could not start powershell.exe")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let message: String = stderr.trim().chars().take(300).collect();
        bail!("powershell failed: {message}");
    }

    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// List the Start-menu app that best matches `name`, then prove a window
/// appeared. Start-Process succeeding only means a process was created, so the
/// result is checked against a real window: a window set diff would credit any
/// window that happens to appear (a "Pick an application" dialog from a broken
/// URL association, another app's splash) to the launch.
///
/// A Store app draws its window in an ApplicationFrameHost frame, not in its
/// own process (Calculator's process reports no main window at all), so those
/// are matched by frame title instead of by MainWindowHandle. Cloaked frames
/// are skipped or a suspended app's hidden window would count as an open one.
/// A process that exits right after the hand-off (a URL, or launching Notepad
/// when its window already has tabs) leaves nothing to check, and that is
/// reported as started, never as opened; the fallback says "no window found"
/// because that is what was observed, not a claim that none exists.
const OPEN_APP: &str = r#"
$ErrorActionPreference = 'Stop'
$n = $env:ALFRED_ARG
if ([string]::IsNullOrWhiteSpace($n)) { throw 'no application name given' }

$app = Get-StartApps | Where-Object { $_.Name -like "*$n*" } | Select-Object -First 1
if ($null -ne $app) {
  Add-Type -Namespace AlfredNative -Name Win -MemberDefinition '[StructLayout(LayoutKind.Sequential)] public struct RECT { public int Left; public int Top; public int Right; public int Bottom; } public delegate bool EnumProc(IntPtr h, IntPtr l); [DllImport("user32.dll")] public static extern bool EnumWindows(EnumProc cb, IntPtr l); [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr h); [DllImport("user32.dll")] public static extern IntPtr GetWindow(IntPtr h, uint cmd); [DllImport("user32.dll", CharSet = CharSet.Unicode)] public static extern int GetWindowText(IntPtr h, System.Text.StringBuilder t, int c); [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h, out RECT r); [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr h, out uint owner); [DllImport("dwmapi.dll")] public static extern int DwmGetWindowAttribute(IntPtr h, int attr, out int value, int size); public static long[] Frames() { var list = new System.Collections.Generic.List<long>(); EnumWindows((h, l) => { if (!IsWindowVisible(h)) return true; if (GetWindow(h, 4) != IntPtr.Zero) return true; RECT r; if (!GetWindowRect(h, out r)) return true; if (r.Right - r.Left <= 0 || r.Bottom - r.Top <= 0) return true; int cloaked; if (DwmGetWindowAttribute(h, 14, out cloaked, 4) == 0 && cloaked != 0) return true; list.Add(h.ToInt64()); return true; }, IntPtr.Zero); return list.ToArray(); } public static string TitleOf(long h) { var t = new System.Text.StringBuilder(512); GetWindowText(new IntPtr(h), t, 512); return t.ToString(); } public static uint OwnerOf(long h) { uint owner; GetWindowThreadProcessId(new IntPtr(h), out owner); return owner; }'
  $search = ($app.Name -replace '[^A-Za-z0-9]', '').ToLower()
  $before = @{}
  $hosts = @(Get-Process ApplicationFrameHost -ErrorAction SilentlyContinue | ForEach-Object { $_.Id })
  foreach ($h in [AlfredNative.Win]::Frames()) {
    if ($hosts -contains [AlfredNative.Win]::OwnerOf($h)) { $before[$h] = $true }
  }
  Start-Process ("shell:AppsFolder\" + $app.AppID)
  $existing = ''
  for ($i = 0; $i -lt 30; $i++) {
    Start-Sleep -Milliseconds 100
    $hosts = @(Get-Process ApplicationFrameHost -ErrorAction SilentlyContinue | ForEach-Object { $_.Id })
    foreach ($h in [AlfredNative.Win]::Frames()) {
      if (-not ($hosts -contains [AlfredNative.Win]::OwnerOf($h))) { continue }
      $title = [AlfredNative.Win]::TitleOf($h)
      if ([string]::IsNullOrWhiteSpace($title)) { continue }
      if (-not ($title -replace '[^A-Za-z0-9]', '').ToLower().Contains($search)) { continue }
      if ($before.ContainsKey($h)) {
        if ($existing -eq '') { $existing = $title }
        continue
      }
      'opened "' + $title + '"'
      return
    }
    if ($existing -ne '' -and $i -ge 5) { 'already open: "' + $existing + '"'; return }
  }
  if ($existing -ne '') { 'already open: "' + $existing + '"'; return }
  'started ' + $app.Name + ' (no window found)'
  return
}

if ($n -match '^[a-zA-Z][a-zA-Z0-9+.-]+:') {
  Start-Process $n
  'started ' + $n + ' (a tab or window may have opened)'
  return
}

try { $p = Start-Process $n -PassThru } catch { throw ("no application matching '" + $n + "'") }
for ($i = 0; $i -lt 30; $i++) {
  $now = Get-Process -Id $p.Id -ErrorAction SilentlyContinue
  if ($null -eq $now) { break }
  $handle = 0
  $title = ''
  try { $handle = $now.MainWindowHandle; $title = $now.MainWindowTitle } catch { $handle = 0 }
  if ($handle -ne 0 -and -not [string]::IsNullOrWhiteSpace($title)) {
    Start-Sleep -Milliseconds 500
    $still = Get-Process -Id $p.Id -ErrorAction SilentlyContinue
    $kept = $false
    if ($null -ne $still) { try { $kept = $still.MainWindowHandle -ne 0 } catch { $kept = $false } }
    if ($kept) { 'opened "' + $title + '"'; return }
    break
  }
  Start-Sleep -Milliseconds 100
}
'started ' + $n + ' (no window found)'
"#;

/// Ask a window to close and then check that it did. Deliberately
/// `CloseMainWindow` only: killing a process is how you lose unsaved work, so
/// this never escalates. "asked to close" without looking would let an app
/// sitting on a save prompt be reported as closed.
const CLOSE_APP: &str = r#"
$ErrorActionPreference = 'Stop'
$n = $env:ALFRED_ARG
$procs = @(Get-Process | Where-Object { ($_.MainWindowTitle -like "*$n*") -or ($_.ProcessName -like "*$n*") })
if ($procs.Count -eq 0) { "nothing matched '$n'"; return }
$closed = @()
$stubborn = @()
foreach ($p in $procs) {
  if (-not $p.CloseMainWindow()) { continue }
  $gone = $false
  for ($i = 0; $i -lt 30; $i++) {
    Start-Sleep -Milliseconds 50
    $now = Get-Process -Id $p.Id -ErrorAction SilentlyContinue
    if ($null -eq $now -or $now.MainWindowHandle -eq 0) { $gone = $true; break }
  }
  if ($gone) { $closed += $p.ProcessName } else { $stubborn += $p.ProcessName }
}
$lines = @()
if ($closed.Count -gt 0) { $lines += 'closed: ' + ($closed -join ', ') }
if ($stubborn.Count -gt 0) { $lines += 'asked to close, still open (it may be waiting on a save prompt): ' + ($stubborn -join ', ') }
if ($lines.Count -eq 0) { "matched $($procs.Count) process(es) but none had a window to close" }
else { $lines -join "`n" }
"#;

/// Bring a window to the foreground and prove it got there. Reporting success
/// without checking would let `type_text` fire into the wrong window.
const FOCUS_WINDOW: &str = r#"
$ErrorActionPreference = 'Stop'
$n = $env:ALFRED_ARG
Add-Type -Namespace AlfredNative -Name Win -MemberDefinition '[DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr hWnd); [DllImport("user32.dll")] public static extern bool ShowWindow(IntPtr hWnd, int nCmdShow); [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();'
$p = Get-Process | Where-Object { $_.MainWindowTitle -like "*$n*" } | Select-Object -First 1
if ($null -eq $p) { throw ("no window matching '" + $n + "'") }
[AlfredNative.Win]::ShowWindow($p.MainWindowHandle, 9) | Out-Null
for ($i = 0; $i -lt 20; $i++) {
  [AlfredNative.Win]::SetForegroundWindow($p.MainWindowHandle) | Out-Null
  Start-Sleep -Milliseconds 50
  if ([AlfredNative.Win]::GetForegroundWindow() -eq $p.MainWindowHandle) { 'focused ' + $p.MainWindowTitle; return }
}
throw ("could not bring '" + $p.MainWindowTitle + "' to the foreground")
"#;

/// Process id and title of the foreground window, tab separated.
const FOREGROUND: &str = r#"
$ErrorActionPreference = 'Stop'
Add-Type -Namespace AlfredNative -Name Win -MemberDefinition '[DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow(); [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr hWnd, out uint owner); [DllImport("user32.dll", CharSet = CharSet.Unicode)] public static extern int GetWindowText(IntPtr hWnd, System.Text.StringBuilder text, int count);'
$h = [AlfredNative.Win]::GetForegroundWindow()
$owner = [uint32]0
[AlfredNative.Win]::GetWindowThreadProcessId($h, [ref]$owner) | Out-Null
$text = New-Object System.Text.StringBuilder 512
[AlfredNative.Win]::GetWindowText($h, $text, $text.Capacity) | Out-Null
[string]$owner + "`t" + $text.ToString()
"#;

/// Process id and title of the top-level window at a screen point, or `none`
/// when the point is off-screen.
const WINDOW_AT: &str = r#"
$ErrorActionPreference = 'Stop'
Add-Type -Namespace AlfredNative -Name Win -MemberDefinition '[StructLayout(LayoutKind.Sequential)] public struct POINT { public int X; public int Y; public POINT(int x, int y) { X = x; Y = y; } } [DllImport("user32.dll")] public static extern IntPtr WindowFromPoint(POINT p); [DllImport("user32.dll")] public static extern IntPtr GetAncestor(IntPtr hWnd, uint flags); [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr hWnd, out uint owner); [DllImport("user32.dll", CharSet = CharSet.Unicode)] public static extern int GetWindowText(IntPtr hWnd, System.Text.StringBuilder text, int count);'
$parts = $env:ALFRED_ARG.Split(',')
$x = [int]$parts[0]
$y = [int]$parts[1]
$h = [AlfredNative.Win]::WindowFromPoint([AlfredNative.Win+POINT]::new($x, $y))
if ($h -eq [IntPtr]::Zero) { 'none'; return }
$root = [AlfredNative.Win]::GetAncestor($h, 2)
if ($root -ne [IntPtr]::Zero) { $h = $root }
$owner = [uint32]0
[AlfredNative.Win]::GetWindowThreadProcessId($h, [ref]$owner) | Out-Null
$text = New-Object System.Text.StringBuilder 512
[AlfredNative.Win]::GetWindowText($h, $text, $text.Capacity) | Out-Null
[string]$owner + "`t" + $text.ToString()
"#;

const LIST_WINDOWS: &str = r#"
$items = @(Get-Process | Where-Object { $_.MainWindowTitle -ne '' } | Select-Object -First 40 |
  ForEach-Object { $_.ProcessName + ' | ' + $_.MainWindowTitle })
if ($items.Count -eq 0) { 'no visible windows' } else { $items -join "`n" }
"#;

/// Text currently on the clipboard, verbatim.
const GET_CLIPBOARD: &str = r#"
$ErrorActionPreference = 'Stop'
Get-Clipboard -Raw
"#;

/// The text arrives in `ALFRED_ARG`, never in the script source: copying a
/// pasted URL must not be able to become a command.
const SET_CLIPBOARD: &str = r#"
$ErrorActionPreference = 'Stop'
Set-Clipboard -Value $env:ALFRED_ARG
'ok'
"#;

/// Save the whole virtual desktop to the path in `ALFRED_ARG`.
const SCREENSHOT: &str = r#"
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName System.Drawing
$vs = [System.Windows.Forms.SystemInformation]::VirtualScreen
$bmp = New-Object System.Drawing.Bitmap $vs.Width, $vs.Height
$g = [System.Drawing.Graphics]::FromImage($bmp)
$g.CopyFromScreen($vs.X, $vs.Y, 0, 0, $bmp.Size)
$bmp.Save($env:ALFRED_ARG, [System.Drawing.Imaging.ImageFormat]::Png)
$g.Dispose(); $bmp.Dispose()
'saved'
"#;

/// Foreground window as (process id, title).
async fn foreground_window() -> Result<(u32, String)> {
    let output = powershell(FOREGROUND, None).await?;
    let mut parts = output.splitn(2, '\t');

    let pid = parts
        .next()
        .map(str::trim)
        .and_then(|value| value.parse::<u32>().ok())
        .context("could not read the foreground window")?;
    let title = parts.next().unwrap_or_default().trim().to_string();

    Ok((pid, title))
}

/// The top-level window at a screen point, or `None` when nothing is there.
async fn window_at(x: i32, y: i32) -> Result<Option<(u32, String)>> {
    let output = powershell(WINDOW_AT, Some(&format!("{x},{y}"))).await?;
    if output.trim() == "none" {
        return Ok(None);
    }

    let mut parts = output.splitn(2, '\t');
    let pid = parts
        .next()
        .map(str::trim)
        .and_then(|value| value.parse::<u32>().ok())
        .context("could not read the window at that point")?;
    let title = parts.next().unwrap_or_default().trim().to_string();

    Ok(Some((pid, title)))
}

/// Bring `window` to the foreground before injecting keys, so the text lands in
/// the app the user asked about even though the island had focus a moment ago.
async fn target_window(window: Option<&String>) -> Result<String> {
    if let Some(window) = window {
        powershell(FOCUS_WINDOW, Some(window)).await?;
    }

    let (pid, title) = foreground_window().await?;
    keystroke_target(std::process::id(), pid, &title)
}

/// Run one blocking input call off the async runtime. These actions have
/// nothing to report, so they return an empty result string.
fn on_input_thread<F>(work: F) -> PlatformFuture<'static>
where
    F: FnOnce() -> Result<()> + Send + 'static,
{
    Box::pin(async move {
        tokio::task::spawn_blocking(work)
            .await
            .context("input thread panicked")??;
        Ok(String::new())
    })
}

impl Platform for WindowsPlatform {
    fn name(&self) -> &'static str {
        "Windows"
    }

    fn open_app<'a>(&'a self, name: &'a str) -> PlatformFuture<'a> {
        Box::pin(async move { powershell(OPEN_APP, Some(name)).await })
    }

    fn close_app<'a>(&'a self, target: &'a str) -> PlatformFuture<'a> {
        Box::pin(async move { powershell(CLOSE_APP, Some(target)).await })
    }

    fn focus_window<'a>(&'a self, target: &'a str) -> PlatformFuture<'a> {
        Box::pin(async move { powershell(FOCUS_WINDOW, Some(target)).await })
    }

    fn list_windows(&self) -> PlatformFuture<'_> {
        Box::pin(async move { powershell(LIST_WINDOWS, None).await })
    }

    fn type_text<'a>(&'a self, text: &'a str, window: Option<&'a str>) -> PlatformFuture<'a> {
        let text = text.to_string();
        let window = window.map(str::to_string);
        Box::pin(async move {
            let title = target_window(window.as_ref()).await?;

            on_input_thread(move || input::type_text(&text)).await?;
            Ok(if title.is_empty() {
                "typed".to_string()
            } else {
                format!("typed into \"{title}\"")
            })
        })
    }

    fn press_keys<'a>(&'a self, combo: &'a str, window: Option<&'a str>) -> PlatformFuture<'a> {
        let combo = combo.to_string();
        let window = window.map(str::to_string);
        Box::pin(async move {
            let title = target_window(window.as_ref()).await?;

            let chord = combo.clone();
            on_input_thread(move || input::press_keys(&chord)).await?;
            Ok(if title.is_empty() {
                "pressed".to_string()
            } else {
                format!("pressed {combo} in \"{title}\"")
            })
        })
    }

    fn click(&self, x: i32, y: i32) -> PlatformFuture<'_> {
        Box::pin(async move {
            // Know what the click hits before sending it: an off-screen point
            // clamps to the screen edge in SendInput, which is a real click on
            // something the user never asked for.
            let title = pointed_window(std::process::id(), window_at(x, y).await?, x, y, "click")?;

            on_input_thread(move || input::click(x, y)).await?;
            Ok(if title.is_empty() {
                format!("clicked at {x}, {y}")
            } else {
                format!("clicked at {x}, {y} in \"{title}\"")
            })
        })
    }

    fn scroll(&self, clicks: i32, position: Option<(i32, i32)>) -> PlatformFuture<'_> {
        Box::pin(async move {
            let aimed = match position {
                Some((x, y)) => {
                    let title =
                        pointed_window(std::process::id(), window_at(x, y).await?, x, y, "scroll")?;
                    Some((x, y, title))
                }
                None => None,
            };

            on_input_thread(move || input::scroll(clicks, position)).await?;

            let direction = if clicks < 0 { "up" } else { "down" };
            Ok(match aimed {
                Some((x, y, title)) if !title.is_empty() => format!(
                    "scrolled {direction} {} at {x}, {y} in \"{title}\"",
                    clicks.abs()
                ),
                Some((x, y, _)) => {
                    format!("scrolled {direction} {} at {x}, {y}", clicks.abs())
                }
                None => String::new(),
            })
        })
    }

    fn get_clipboard(&self) -> PlatformFuture<'_> {
        Box::pin(async move { powershell(GET_CLIPBOARD, None).await })
    }

    fn set_clipboard<'a>(&'a self, text: &'a str) -> PlatformFuture<'a> {
        Box::pin(async move {
            powershell(SET_CLIPBOARD, Some(text)).await?;
            Ok(String::new())
        })
    }

    fn screenshot(&self) -> PlatformFuture<'_> {
        Box::pin(async move {
            let path = std::env::temp_dir().join(format!(
                "alfred-shot-{}-{}.png",
                std::process::id(),
                chrono::Local::now().timestamp_millis()
            ));
            let path_string = path.to_string_lossy().to_string();

            powershell(SCREENSHOT, Some(&path_string)).await?;

            let bytes = tokio::fs::read(&path).await.with_context(|| {
                format!("screenshot file was not written to {}", path.display())
            })?;
            let _ = tokio::fs::remove_file(&path).await;

            screenshot::to_data_url(&bytes)
        })
    }
}
