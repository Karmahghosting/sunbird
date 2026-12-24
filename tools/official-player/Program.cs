// Isolated Windows player for Sunbird. No shell, browser profile, arbitrary
// page, credentials, downloaded files, script bridge or local folder mapping.
using System;
using System.Drawing;
using System.Globalization;
using System.IO;
using System.Linq;
using System.Text;
using System.Text.RegularExpressions;
using System.Threading;
using System.Windows.Forms;
using Microsoft.Web.WebView2.Core;

internal sealed class Target {
    public const string Origin = "https://sunbird-player.invalid/";
    public readonly string Frame;
    public readonly bool YouTube;

    private Target(string frame, bool youtube) { Frame = frame; YouTube = youtube; }

    public static Target Parse(string request) {
        if (String.IsNullOrEmpty(request) || request.Length > 48) return null;
        var fields = request.Split(' ');
        if (fields.Length != 3 || !Regex.IsMatch(fields[2], @"\A(?:0|[1-9][0-9]{0,5})\z")) return null;
        int offset = Int32.Parse(fields[2], CultureInfo.InvariantCulture);
        if (fields[0] == "youtube" && Regex.IsMatch(fields[1], @"\A[A-Za-z0-9_-]{11}\z") && offset <= 604800)
            return new Target("https://www.youtube-nocookie.com/embed/" + fields[1] + "?autoplay=0&start=" + fields[2], true);
        if (offset != 0 || !Regex.IsMatch(fields[1], @"\A[1-9][0-9]{0,15}\z")) return null;
        string kind = fields[0] == "tidal-track" ? "tracks" : fields[0] == "tidal-album" ? "albums" : null;
        return kind == null ? null : new Target("https://embed.tidal.com/" + kind + "/" + fields[1] + "?disableAnalytics=true", false);
    }

    public bool Permits(string address) {
        Uri url;
        if (!Uri.TryCreate(address, UriKind.Absolute, out url) || url.Scheme != "https" ||
            !url.IsDefaultPort || url.UserInfo.Length != 0 || url.HostNameType != UriHostNameType.Dns) return false;
        var host = url.IdnHost.ToLowerInvariant();
        var hosts = YouTube ? new [] { "youtube-nocookie.com", "youtube.com", "ytimg.com", "googlevideo.com", "ggpht.com", "youtubei.googleapis.com", "www.gstatic.com" }
            : new [] { "tidal.com", "tidalhifi.com", "wimpmusic.com" };
        return hosts.Any(name => host == name || host.EndsWith("." + name, StringComparison.Ordinal));
    }

    public byte[] Document() {
        string html = "<!doctype html><meta charset=utf-8><meta name=referrer content=origin>" +
            "<style>body{margin:0;background:#111}iframe{display:block;width:100%;height:100vh;border:0}</style>" +
            "<iframe sandbox='allow-scripts allow-same-origin' allow='encrypted-media; fullscreen' src='" +
            Frame.Replace("&", "&amp;") + "'></iframe>";
        return Encoding.UTF8.GetBytes(html);
    }
}

internal sealed class Player : Form {
    private readonly Target target;
    private readonly string storage;
    private CoreWebView2Controller controller;
    public int Result = 1;

    public Player(Target value, string data) {
        target = value;
        storage = data;
        Text = target.YouTube ? "Sunbird · YouTube" : "Sunbird · TIDAL";
        ClientSize = target.YouTube ? new Size(850, 478) : new Size(650, 310);
        MinimumSize = new Size(380, 210);
        StartPosition = FormStartPosition.CenterScreen;
        BackColor = Color.FromArgb(17, 17, 17);
        Resize += delegate { if (controller != null) controller.Bounds = ClientRectangle; };
        Shown += Start;
        FormClosed += delegate {
            if (controller != null) {
                var previous = controller;
                controller = null;
                try { previous.CoreWebView2.CookieManager.DeleteAllCookies(); } catch { }
                previous.Close();
            }
        };
    }

    private async void Start(object sender, EventArgs args) {
        try {
            // End the private session when the SDK closes its pipe or exits.
            var monitor = new Thread(delegate() {
                try { Console.In.Read(); } catch { }
                try { BeginInvoke(new Action(Close)); } catch (InvalidOperationException) { }
            });
            monitor.IsBackground = true;
            monitor.Start();
            var options = new CoreWebView2EnvironmentOptions {
                AllowSingleSignOnUsingOSPrimaryAccount = false,
                AreBrowserExtensionsEnabled = false,
                ExclusiveUserDataFolderAccess = true,
                EnableTrackingPrevention = true
            };
            var env = await CoreWebView2Environment.CreateAsync(null, storage, options);
            if (IsDisposed || !String.Equals(Path.GetFullPath(env.UserDataFolder).TrimEnd('\\'), storage, StringComparison.OrdinalIgnoreCase)) {
                if (!IsDisposed) Close();
                return;
            }
            var profile = env.CreateCoreWebView2ControllerOptions();
            profile.IsInPrivateModeEnabled = true;
            var browser = await env.CreateCoreWebView2ControllerAsync(Handle, profile);
            if (IsDisposed) { browser.Close(); return; }
            controller = browser;
            controller.AllowExternalDrop = false;
            controller.Bounds = ClientRectangle;
            var web = controller.CoreWebView2;
            if (!web.Profile.IsInPrivateModeEnabled) { Close(); return; }
            web.Profile.IsPasswordAutosaveEnabled = false;
            web.Profile.IsGeneralAutofillEnabled = false;
            web.Profile.PreferredTrackingPreventionLevel = CoreWebView2TrackingPreventionLevel.Strict;
            web.CookieManager.DeleteAllCookies();
            var settings = web.Settings;
            settings.AreHostObjectsAllowed = settings.IsWebMessageEnabled = settings.AreDevToolsEnabled = false;
            settings.AreDefaultContextMenusEnabled = settings.AreBrowserAcceleratorKeysEnabled = false;
            settings.AreDefaultScriptDialogsEnabled = settings.IsStatusBarEnabled = settings.IsBuiltInErrorPageEnabled = false;
            settings.IsSwipeNavigationEnabled = false;
            web.NavigationStarting += (s, e) => e.Cancel = e.Uri != Target.Origin;
            web.FrameNavigationStarting += (s, e) => e.Cancel = e.Uri != target.Frame;
            web.NewWindowRequested += (s, e) => e.Handled = true;
            web.DownloadStarting += (s, e) => { e.Cancel = true; e.Handled = true; };
            web.SaveAsUIShowing += (s, e) => { e.Cancel = true; e.SuppressDefaultDialog = true; };
            web.BasicAuthenticationRequested += (s, e) => e.Cancel = true;
            web.ClientCertificateRequested += (s, e) => { e.Cancel = true; e.Handled = true; };
            web.LaunchingExternalUriScheme += (s, e) => e.Cancel = true;
            web.PermissionRequested += (s, e) => {
                e.State = CoreWebView2PermissionState.Deny;
                e.SavesInProfile = false;
                e.Handled = true;
            };
            web.AddWebResourceRequestedFilter("*", CoreWebView2WebResourceContext.All, CoreWebView2WebResourceRequestSourceKinds.All);
            web.WebResourceRequested += (s, e) => {
                var req = e.Request;
                if (req.Uri == Target.Origin && req.Method == "GET") {
                    string frame = target.YouTube ? "https://www.youtube-nocookie.com" : "https://embed.tidal.com";
                    string headers = "Content-Type: text/html; charset=utf-8\r\nCache-Control: no-store\r\n" +
                        "Content-Security-Policy: default-src 'none'; frame-src " + frame +
                        "; style-src 'unsafe-inline'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";
                    e.Response = env.CreateWebResourceResponse(new MemoryStream(target.Document()), 200, "OK", headers);
                } else if (!target.Permits(req.Uri) || (e.ResourceContext == CoreWebView2WebResourceContext.Document && req.Uri != target.Frame)) {
                    e.Response = env.CreateWebResourceResponse(null, 403, "Blocked", "Cache-Control: no-store");
                } else {
                    foreach (var header in new [] { "Cookie", "Authorization", "Proxy-Authorization" })
                        if (req.Headers.Contains(header)) req.Headers.RemoveHeader(header);
                }
            };
            web.FrameNavigationCompleted += (s, e) => {
                if (e.IsSuccess) Result = 0;
                else if (e.WebErrorStatus != CoreWebView2WebErrorStatus.OperationCanceled) Close();
            };
            web.ProcessFailed += (s, e) => { Result = 1; Close(); };
            web.Navigate(Target.Origin);
        } catch { if (!IsDisposed) Close(); }
    }
}

internal static class Program {
    private static void Clean(DirectoryInfo dir) {
        if (!dir.Exists || (dir.Attributes & FileAttributes.ReparsePoint) != 0) return;
        foreach (var entry in dir.EnumerateFileSystemInfos()) {
            if ((entry.Attributes & FileAttributes.ReparsePoint) != 0) continue;
            if (entry is DirectoryInfo) Clean((DirectoryInfo)entry);
            else entry.Delete();
        }
        dir.Delete();
    }

    [STAThread]
    private static int Main() {
        if (!Console.IsInputRedirected) return 1;
        string data = Path.Combine(Path.GetFullPath(Path.GetTempPath()), "SunbirdPlayer-" + Guid.NewGuid().ToString("N"));
        if (Directory.Exists(data) || new Uri(data).IsUnc) return 1;
        var input = new StringBuilder();
        while (input.Length <= 48) {
            int c = Console.In.Read();
            if (c == 10) break;
            if (c < 32 || c > 126) return 1;
            input.Append((char)c);
        }
        Target target = Target.Parse(input.ToString());
        if (target == null) return 1;
        Directory.CreateDirectory(data);
        try {
            CoreWebView2Environment.SetLoaderDllFolderPath(AppDomain.CurrentDomain.BaseDirectory);
            Application.EnableVisualStyles();
            using (var player = new Player(target, data)) {
                Application.Run(player);
                return player.Result;
            }
        } catch { return 1; }
        finally {
            for (int i = 0; i < 10; i++) {
                try { Clean(new DirectoryInfo(data)); break; }
                catch (IOException) { Thread.Sleep(100); }
                catch (UnauthorizedAccessException) { break; }
            }
        }
    }
}
