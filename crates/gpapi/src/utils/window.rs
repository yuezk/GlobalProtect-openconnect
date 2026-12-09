use tauri::WebviewWindow;

#[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "openbsd"))]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WindowTypeHint {
  Dialog,
  Utility,
}

#[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "openbsd"))]
pub fn is_screen_composited() -> bool {
  gtk::gdk::Screen::default().is_some_and(|screen| screen.is_composited())
}

#[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "openbsd"))]
pub fn set_window_type_hint(window: &WebviewWindow, hint: WindowTypeHint) -> anyhow::Result<()> {
  use gtk::{gdk, traits::GtkWindowExt};

  let hint = match hint {
    WindowTypeHint::Dialog => gdk::WindowTypeHint::Dialog,
    WindowTypeHint::Utility => gdk::WindowTypeHint::Utility,
  };

  window.gtk_window()?.set_type_hint(hint);
  Ok(())
}

/// Returns the frame-to-content height difference for a standard titled macOS window.
/// This is nonzero only on macOS.
pub fn get_title_bar_height() -> f64 {
  #[cfg(target_os = "macos")]
  {
    macos_title_bar_height(os_info::get().version())
  }
  #[cfg(not(target_os = "macos"))]
  {
    0.0
  }
}

#[cfg(target_os = "macos")]
fn macos_title_bar_height(version: &os_info::Version) -> f64 {
  if version.ge(&os_info::Version::from_string("26.0.0")) {
    32.0
  } else {
    28.0
  }
}

pub trait WindowExt {
  fn raise(&self) -> anyhow::Result<()>;
}

impl WindowExt for WebviewWindow {
  #[cfg(target_os = "macos")]
  fn raise(&self) -> anyhow::Result<()> {
    self.show()?;
    self.set_focus()?;
    Ok(())
  }

  #[cfg(target_os = "windows")]
  fn raise(&self) -> anyhow::Result<()> {
    self.show()?;
    Ok(())
  }

  #[cfg(not(any(target_os = "macos", target_os = "windows")))]
  fn raise(&self) -> anyhow::Result<()> {
    unix::raise_window(self)
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[cfg(target_os = "macos")]
  #[test]
  fn uses_the_current_macos_title_bar_height() {
    assert_eq!(macos_title_bar_height(&os_info::Version::from_string("25.9.0")), 28.0);
    assert_eq!(macos_title_bar_height(&os_info::Version::from_string("26.0.0")), 32.0);
  }

  #[cfg(not(target_os = "macos"))]
  #[test]
  fn native_title_bar_height_is_zero_without_a_native_macos_title_bar() {
    assert_eq!(get_title_bar_height(), 0.0);
  }
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
mod unix {
  use gtk::{
    EventBox,
    glib::CastNone,
    traits::{EventBoxExt, GtkWindowExt, WidgetExt},
  };
  use log::warn;
  use tauri::WebviewWindow;

  pub fn raise_window(win: &WebviewWindow) -> anyhow::Result<()> {
    let window = win.clone();
    win.run_on_main_thread(move || {
      let gtk_window = match window.gtk_window() {
        Ok(gtk_window) => gtk_window,
        Err(error) => {
          warn!("Could not present window {}: {error}", window.label());
          return;
        }
      };

      // Tao uses an EventBox as the titlebar for undecorated Wayland windows.
      if let Some(titlebar) = gtk_window.titlebar().and_downcast::<EventBox>() {
        titlebar.set_above_child(false);
      }

      let timestamp = gtk::current_event_time();
      if !gtk_window.is_visible() {
        // Show WebKit and its GTK containers along with the toplevel.
        gtk_window.show_all();
      }
      gtk_window.present_with_time(timestamp);
    })?;
    win.hide_menu()?;
    Ok(())
  }
}
