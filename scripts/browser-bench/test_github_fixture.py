import unittest
from pathlib import Path
from unittest.mock import MagicMock, Mock, call, patch

import github_fixture as fixture


CSS = "https://github.githubassets.com/assets/main.css"
LINK = f'<link rel="stylesheet" href="{CSS}">'


def response(status=200, mime="text/css", body=b"a{}", location=""):
    reply = Mock(status=status, length=0)
    reply.getheader.side_effect = {"Location": location, "Content-Type": mime}.get
    reply.read1.side_effect = [body, b""]
    return reply


class FixtureTests(unittest.TestCase):
    def test_inventory_counts_repeated_styles_without_page_text(self):
        sample = '<style>@media all {p:has(b){color:red}}</style>' * 2 + '<p>@media</p>'
        text = Mock()
        text.read_text.return_value = sample
        counts = fixture.inventory(text)
        self.assertEqual((counts["tags"], counts["style_blocks"]), (3, 2))
        self.assertEqual((counts["media"], counts["has"]), (2, 2))

    def test_cascade_keeps_duplicates_without_refetching(self):
        fetch = Mock(side_effect=[".a{}", ".b{}"])
        html = LINK + "<style>b{color:red}</style>" + LINK.replace("main", "second") + LINK
        fragment, counts = fixture.prepare(html, fetch)
        self.assertEqual(fragment, "<style>.a{}</style><style>b{color:red}</style>"
                                   "<style>.b{}</style><style>.a{}</style>")
        self.assertEqual(fetch.call_args_list, [call(CSS), call(CSS.replace("main", "second"))])
        self.assertEqual(counts, {"stylesheets": 3, "unique_stylesheets": 2})

    def test_removes_active_content_and_private_attributes(self):
        html = LINK + """
        <meta name="csrf-token" content="secret"><base href="secret">
        <script>secret</script><noscript><iframe>secret</iframe></noscript>
        <form action="secret"><input value="secret" formaction="secret"></form>
        <a href="javascript:secret" onclick="secret" data-token="secret" data-hydro-click="secret"
           id="hero" class="a &amp; b" data-color-mode="dark">A &lt; B</a>
        <img srcset="secret" src="secret" style="background:url('secret')">
        <style>@import "secret"; @font-face{src:url(secret)} i{color:blue}</style>
        """
        fragment, _ = fixture.prepare(html, lambda _: 'a{background:image-set("secret" 2x)}')
        self.assertNotRegex(fragment, r"secret|<script|<iframe|<link|@import|@font-face|url\(")
        self.assertIn('id="hero" class="a &amp; b" data-color-mode="dark">A &lt; B', fragment)
        self.assertIn("i{color:blue}", fragment)

    def test_links_outside_allowlist_are_never_requested(self):
        urls = [CSS + "?token=x", CSS + "#a", CSS.replace("/main", "/../main"),
                CSS.replace("main", "%2e%2e/main"), CSS.replace("https", "http"),
                CSS.replace(".com", ".com.evil"), CSS.replace("//", "//user@")]
        fetch = Mock(return_value="a{}")
        fixture.prepare(LINK + "".join(LINK.replace(CSS, u) for u in urls), fetch)
        fetch.assert_called_once_with(CSS)

    def test_limits_and_bad_markup(self):
        for html in ["", LINK + "<script>", LINK * (fixture.MAX_STYLES + 1)]:
            with self.subTest(length=len(html)), self.assertRaises(ValueError):
                fixture.prepare(html, lambda _: "a{}")
        with self.assertRaises(ValueError):
            fixture.prepare(LINK, lambda _: '</style><script>alert(1)</script>')

    @patch.object(fixture.http.client, "HTTPSConnection")
    def test_redirects_checked_before_each_connection(self, connect):
        for src, dst in [(CSS, fixture.HOME), (fixture.HOME, CSS), (CSS, "//evil.com/x.css"),
                         (CSS, CSS.replace(".com", ".com:443")), (CSS, CSS + "?x")]:
            with self.subTest(dst=dst):
                connect.reset_mock()
                connect.return_value.getresponse.side_effect = [
                    response(302, location=src), response(307, location=dst)]
                with self.assertRaises(ValueError):
                    fixture._download(src, float("inf"))
                self.assertEqual(connect.call_count, 2)
                self.assertEqual(connect.return_value.close.call_count, 2)

    @patch.object(fixture.http.client, "HTTPSConnection")
    def test_capture_is_anonymous_and_exclusive(self, connect):
        path = MagicMock(spec=Path)
        path.exists.return_value = path.is_symlink.return_value = False
        connect.return_value.getresponse.side_effect = [
            response(mime="text/html", body=LINK.encode()),
            response(302, location="/assets/other.css"), response()]
        self.assertEqual(fixture.capture(path)["stylesheets"], 1)
        path.open.assert_called_once_with("xb")
        path.open.return_value.__enter__.return_value.write.assert_called_once_with(b"<style>a{}</style>")
        for request in connect.return_value.request.call_args_list:
            self.assertEqual(set(request.kwargs["headers"]), {"User-Agent"})
        path.exists.return_value = True
        with self.assertRaises(FileExistsError):
            fixture.capture(path)
        self.assertEqual(connect.call_count, 3)

    @patch.object(fixture.http.client, "HTTPSConnection")
    def test_download_failure_creates_nothing(self, connect):
        path = MagicMock(spec=Path)
        path.exists.return_value = path.is_symlink.return_value = False
        for bad in [response(status=403), response(mime="text/html"), response(body=b""),
                    response(body=b"a" * (fixture.MAX_BYTES + 1)), TimeoutError()]:
            connect.return_value.getresponse.side_effect = [
                response(mime="text/html", body=LINK.encode()), bad]
            with self.assertRaises((ValueError, TimeoutError)):
                fixture.capture(path)
        path.open.assert_not_called()
