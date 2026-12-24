// Standalone offline tests. This entry point never starts a form or WebView.
using System;
using System.Text;

internal static class PolicyTests {
    private static void Check(bool success) {
        if (!success) throw new Exception("Invalid player policy");
    }

    public static void Main() {
        var video = Target.Parse("youtube ABCd_-01234 13");
        Check(video.Frame == "https://www.youtube-nocookie.com/embed/ABCd_-01234?autoplay=0&start=13");
        Check(Encoding.UTF8.GetString(video.Document()).Contains("autoplay=0&amp;start=13"));
        Check(video.Permits("https://i.ytimg.com/test"));
        Check(!video.Permits("https://embed.tidal.com/test"));
        Check(Target.Parse("tidal-track 123 0").Frame == "https://embed.tidal.com/tracks/123?disableAnalytics=true");
        var album = Target.Parse("tidal-album 123 0");
        Check(album.Frame == "https://embed.tidal.com/albums/123?disableAnalytics=true");
        Check(album.Permits("https://embed.tidal.com/example"));
        Check(!album.Permits("https://www.youtube.com/"));
        foreach (var request in new [] { "youtube ABCd_-01234 660000", "youtube ABCd_-01234 -1",
                "youtube ABCd_-01234 1.5", "youtube ../Hi123456 0", "tidal-track +123 0",
                "tidal-track 0123 0", "tidal-album 123 1", "tidal-album 123 0\n", "open https://example.com 0" })
            Check(Target.Parse(request) == null);
        foreach (var url in new [] { "http://youtube.com/", "https://youtube.com.invalid/", "https://embed.tidal.com@other.test/",
                "https://tidal.com:8443/", "https://127.0.0.1/", "file:///C:/", "about:blank", "data:text/html,test" })
            Check(!album.Permits(url) && !video.Permits(url));
        Console.WriteLine("Official player policy checks passed offline.");
    }
}
