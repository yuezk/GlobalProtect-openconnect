# GP Connect download helper

On Linux, FreeBSD, and OpenBSD, the desktop supervisor launches this window
when the selected GUI is missing or has an incompatible version. The helper
downloads the selected interface and asks the service to install it. Linux
supports both Tauri and Native Shell. FreeBSD and OpenBSD use Tauri.
Downloads require the service credential and lifetime channel on stdin.

## Appearance

`--theme system|light|dark` controls this window only. The default is `system`,
which follows system appearance and changes while the window is open. Explicit
`light` and `dark` modes override system appearance for that launch. Nothing is
saved by the helper.

Initial downloads follow the system. During Linux Tauri/Native Shell switches,
Desktop Core supplies the running app's saved theme choice to the supervisor,
which forwards it to the helper. There is no `--helper-theme` option on
`gpclient launch-gui`.

The GTK 3 window follows desktop GTK settings in system mode. Explicit modes
select the light or dark Adwaita theme before showing the window.

## XEmbed tray

On X11, `--xembed-tray` runs the GTK 3 tray and menu instead of the download
window. It uses the supervisor's tray protocol on stdin and stdout.

## Development

Linux, FreeBSD, and OpenBSD build the helper by default. To skip it, pass
`BUILD_GUI_HELPER=0` to both `make build` and `make install`. For direct
Cargo builds and tests on these platforms, run these commands from `gp`.

```sh
cargo build -p gpgui-helper
cargo test -p gpgui-helper
# With a graphical session, also exercise the GTK window
cargo test -p gpgui-helper -- --include-ignored
```
