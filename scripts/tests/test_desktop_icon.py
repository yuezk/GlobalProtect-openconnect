"""Render desktop icons through the distro's GdkPixbuf/librsvg loader.

Run with /usr/bin/python3; requires python3-gi and gir1.2-gdkpixbuf-2.0.
"""

from pathlib import Path
import unittest

import gi

gi.require_version("GdkPixbuf", "2.0")
from gi.repository import GdkPixbuf


ROOT = Path(__file__).resolve().parents[2]
DESKTOP_ICON = ROOT / "packaging/files/usr/share/icons/hicolor/scalable/apps/gpgui.svg"
HELPER_ICON = ROOT / "apps/gpgui-helper/icons/96x96.png"


class DesktopIconTests(unittest.TestCase):
    def test_helper_icon_has_native_2x_resolution(self):
        pixbuf = GdkPixbuf.Pixbuf.new_from_file(str(HELPER_ICON))
        self.assert_visible_icon(pixbuf, 96)

    def test_desktop_icon_renders_at_multiple_sizes(self):
        for size in (32, 48, 128, 256, 512):
            with self.subTest(size=size):
                pixbuf = GdkPixbuf.Pixbuf.new_from_file_at_scale(
                    str(DESKTOP_ICON), size, size, True
                )
                self.assert_visible_icon(pixbuf, size)

    def assert_visible_icon(self, pixbuf, size):
        # Unsupported filter primitives can load successfully yet produce an
        # entirely transparent icon, so successful decoding alone is not enough.
        self.assertEqual((pixbuf.get_width(), pixbuf.get_height()), (size, size))
        self.assertTrue(pixbuf.get_has_alpha())
        pixels = pixbuf.get_pixels()
        stride = pixbuf.get_rowstride()
        channels = pixbuf.get_n_channels()
        visible = sum(
            pixels[y * stride + x * channels + channels - 1] > 128
            for y in range(size)
            for x in range(size)
        )
        self.assertGreater(visible, size * size * 0.4)


if __name__ == "__main__":
    unittest.main()
