use std::{io::Cursor, sync::Arc, time::Duration};

use anyhow::Context;
use gpapi::gui::GuiTheme;
use gtk::{Align, Orientation, gdk_pixbuf::Pixbuf, glib, prelude::*};
use tokio::sync::{mpsc, watch};

use crate::updater::GuiUpdater;

pub fn run(updater: GuiUpdater, mut lease: watch::Receiver<bool>, theme: GuiTheme) -> anyhow::Result<()> {
  gtk::init()?;
  gtk::gdk::set_program_class("gpgui-helper");
  if theme != GuiTheme::System {
    let settings = gtk::Settings::default().expect("GTK initialized with a display");
    settings.set_gtk_theme_name(Some("Adwaita"));
    settings.set_gtk_application_prefer_dark_theme(theme == GuiTheme::Dark);
  }

  let window = gtk::Window::new(gtk::WindowType::Toplevel);
  window.set_type_hint(gtk::gdk::WindowTypeHint::Utility);
  window.style_context().add_class("gp-download");
  let style = gtk::CssProvider::new();
  style.load_from_data(include_bytes!("download.css"))?;
  gtk::StyleContext::add_provider_for_screen(
    &gtk::gdk::Screen::default().context("Missing GTK screen")?,
    &style,
    gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
  );
  window.set_title("GPGUI Downloader");
  window.set_position(gtk::WindowPosition::Center);
  window.set_default_size(460, 104);
  window.set_resizable(false);
  window.set_decorated(false);
  let logo = Pixbuf::from_read(Cursor::new(include_bytes!("../icons/96x96.png")))?;
  window.set_icon(Some(&logo));
  window.connect_button_press_event(|window, event| {
    if event.button() == 1 {
      let (x, y) = event.root();
      window.begin_move_drag(1, x as i32, y as i32, event.time());
    }
    glib::Propagation::Proceed
  });

  let row = gtk::Box::new(Orientation::Horizontal, 15);
  row.set_border_width(18);
  let surface = logo
    .create_surface(2, None::<&gtk::gdk::Window>)
    .context("Could not render the GP Connect logo")?;
  row.pack_start(&gtk::Image::from_surface(Some(&surface)), false, false, 0);
  let view = DownloadView::new();
  row.pack_start(&view.pages, true, true, 0);
  window.add(&row);

  let main_loop = glib::MainLoop::new(None, false);
  let exit = main_loop.clone();
  window.connect_destroy(move |_| exit.quit());
  let exit = main_loop.clone();
  glib::MainContext::default().spawn_local(async move {
    tokio::select! {
      _ = lease.wait_for(|active| !*active) => log::info!("Service credential lease ended"),
      _ = view.download(Arc::new(updater)) => (),
    }
    exit.quit();
  });
  window.show_all();
  main_loop.run();
  Ok(())
}

struct DownloadView {
  pages: gtk::Stack,
  progress: gtk::ProgressBar,
  percent: gtk::Label,
  retry: gtk::Button,
}

impl DownloadView {
  fn new() -> Self {
    let pages = gtk::Stack::new();
    pages.set_valign(Align::Center);
    let status = gtk::Box::new(Orientation::Vertical, 4);
    status.add(&title("Getting GP Connect ready"));
    let summary = gtk::Box::new(Orientation::Horizontal, 12);
    summary.add(&gtk::Label::new(Some("This should only take a moment.")));
    let percent = gtk::Label::new(Some("In progress"));
    summary.pack_end(&percent, false, false, 0);
    status.add(&summary);
    let progress = gtk::ProgressBar::new();
    if let Some(accessible) = progress.accessible() {
      accessible.set_name("Update progress");
    }
    progress.set_margin_top(4);
    status.add(&progress);
    pages.add_named(&status, "downloading");

    let error = gtk::Box::new(Orientation::Horizontal, 12);
    let message = gtk::Box::new(Orientation::Vertical, 4);
    if let Some(accessible) = message.accessible() {
      accessible.set_role(gtk::atk::Role::Alert);
    }
    message.set_valign(Align::Center);
    message.add(&title("Couldn’t get GP Connect ready"));
    let description = gtk::Label::new(Some("Please try again."));
    description.set_xalign(0.);
    message.add(&description);
    error.add(&message);
    let retry = gtk::Button::with_label("Retry");
    retry.set_valign(Align::Center);
    retry.style_context().add_class("suggested-action");
    error.pack_end(&retry, false, false, 0);
    pages.add_named(&error, "error");
    Self {
      pages,
      progress,
      percent,
      retry,
    }
  }

  async fn download(self, updater: Arc<GuiUpdater>) {
    let (retry, mut clicks) = mpsc::channel(1);
    self.retry.connect_clicked(move |button| {
      button.set_sensitive(false);
      let _ = retry.try_send(());
    });
    loop {
      self.pages.set_visible_child_name("downloading");
      self.percent.set_text("In progress");
      self.progress.set_fraction(0.);
      match self.run_attempt(Arc::clone(&updater)).await {
        Ok(()) => return,
        Err(error) => log::warn!("GUI update failed: {error:#}"),
      }
      self.pages.set_visible_child_name("error");
      self.retry.set_sensitive(true);
      self.retry.grab_focus();
      if clicks.recv().await.is_none() {
        return;
      }
    }
  }

  async fn run_attempt(&self, updater: Arc<GuiUpdater>) -> anyhow::Result<()> {
    let (progress, latest) = watch::channel(None);
    let mut task = tokio::spawn(async move { updater.update(progress).await });
    loop {
      tokio::select! {
        result = &mut task => return result?,
        _ = glib::timeout_future(Duration::from_millis(80)) => self.show_progress(*latest.borrow()),
      }
    }
  }

  fn show_progress(&self, value: Option<f64>) {
    if let Some(percent) = value {
      self.progress.set_fraction(percent / 100.);
      self.percent.set_text(&format!("{}%", percent.round()));
    } else {
      self.progress.pulse();
    }
  }
}

fn title(text: &str) -> gtk::Label {
  let label = gtk::Label::new(None);
  label.set_markup(&format!("<b>{text}</b>"));
  label.set_xalign(0.);
  label
}
