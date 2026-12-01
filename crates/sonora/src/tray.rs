//! Linux system tray (StatusNotifierItem via `ksni`).
//!
//! The tray lives on its own D-Bus thread; menu callbacks only hand a small
//! [`Command`] to the UI thread through a channel and wake egui. The app
//! drains those commands in `App::logic`, which keeps running while the
//! window is hidden, so tray controls work without a visible window.
//!
//! On other platforms this module compiles to a no-op: Sonora's tray is
//! Linux-only for now (no GTK/libappindicator dependency needed).

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Command {
    Show,
    Minimize,
    Quit,
    PlayPause,
    Previous,
    Next,
    PlaySong(String),
    PlayPlaylist(String),
}

/// One row of a "recent" tray submenu: id for the command, text for the menu.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct RecentItem {
    pub id: String,
    pub label: String,
}

/// Everything the menu paints, snapshot by value from the app each tick.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct Snapshot {
    pub now_playing: String,
    pub playing: bool,
    /// `true` while the window is hidden in the tray.
    pub hidden: bool,
    pub songs: Vec<RecentItem>,
    pub playlists: Vec<RecentItem>,
}

/// The tray service handle plus the UI-side mirror of its state.
///
/// `Default` is always disabled; `start` is called from `main` after the
/// egui context exists (and never from the headless UI tests).
/// Every field is Linux-only, so on other platforms this is an empty no-op.
#[derive(Default)]
pub struct Tray {
    #[cfg(target_os = "linux")]
    handle: Option<ksni::blocking::Handle<TrayModel>>,
    #[cfg(target_os = "linux")]
    rx: Option<std::sync::mpsc::Receiver<Command>>,
    #[cfg(target_os = "linux")]
    wanted: bool,
    #[cfg(target_os = "linux")]
    last: Option<Snapshot>,
}

impl Tray {
    /// Start (or restart) the tray with the user's current preference.
    pub fn start(&mut self, ctx: &egui::Context, enable: bool) {
        #[cfg(target_os = "linux")]
        {
            self.wanted = enable;
            if enable {
                self.spawn(ctx);
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (ctx, enable);
        }
    }

    /// React to the Settings checkbox changing at runtime.
    pub fn set_enabled(&mut self, ctx: &egui::Context, enable: bool) {
        #[cfg(target_os = "linux")]
        {
            if enable == self.wanted {
                return;
            }
            self.wanted = enable;
            if enable {
                self.spawn(ctx);
            } else {
                self.shutdown();
                ctx.request_repaint();
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (ctx, enable);
        }
    }

    /// Drain commands queued by menu clicks on the D-Bus thread.
    pub fn poll(&mut self) -> Vec<Command> {
        #[cfg(target_os = "linux")]
        {
            let mut out = Vec::new();
            if let Some(rx) = &self.rx {
                while let Ok(cmd) = rx.try_recv() {
                    out.push(cmd);
                }
            }
            out
        }
        #[cfg(not(target_os = "linux"))]
        {
            Vec::new()
        }
    }

    /// Push a new menu state, but only when something actually changed
    /// (`Handle::update` crosses a thread boundary on every call).
    pub fn sync(&mut self, snapshot: Snapshot) {
        #[cfg(target_os = "linux")]
        {
            if self.last.as_ref() == Some(&snapshot) {
                return;
            }
            if let Some(handle) = &self.handle {
                let value = snapshot.clone();
                handle.update(move |model| model.apply(value));
            }
            self.last = Some(snapshot);
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = snapshot;
        }
    }

    /// Close the D-Bus service on quit (and on disabling the setting).
    pub fn shutdown(&mut self) {
        #[cfg(target_os = "linux")]
        {
            self.wanted = false;
            self.stop();
        }
    }

    #[cfg(target_os = "linux")]
    fn stop(&mut self) {
        if let Some(handle) = self.handle.take() {
            let _waiter = handle.shutdown();
        }
        self.rx = None;
        self.last = None;
    }

    #[cfg(target_os = "linux")]
    fn spawn(&mut self, ctx: &egui::Context) {
        use ksni::blocking::TrayMethods as _;

        self.stop();
        self.wanted = true;
        let (tx, rx) = std::sync::mpsc::channel();
        let model = TrayModel::new(tx, ctx.clone());
        match model.spawn() {
            Ok(handle) => {
                self.handle = Some(handle);
                self.rx = Some(rx);
                ctx.request_repaint();
            }
            // No StatusNotifierWatcher (GNOME without AppIndicator, a
            // bare WM, …). The app stays fully usable: hiding is only
            // reachable through the tray menu, so there is no trap.
            Err(err) => log::warn!("tray unavailable: {err}"),
        }
    }
}

// ---------------------------------------------------------------------------
// Linux: the StatusNotifierItem model.
// ---------------------------------------------------------------------------

#[cfg(target_os = "linux")]
mod linux {
    use std::sync::LazyLock;

    use image::GenericImageView;
    use ksni::menu::{MenuItem, StandardItem, SubMenu};
    use ksni::{Category, Icon, ToolTip, Tray as KsniTray};

    use super::{Command, RecentItem, Snapshot};

    /// Same icon as the window, converted RGBA → ARGB32 (network order).
    static TRAY_ICON: LazyLock<Icon> = LazyLock::new(|| {
        let img = image::load_from_memory(include_bytes!("../icons/128x128.png"))
            .expect("bundled tray icon is a valid PNG");
        let (width, height) = img.dimensions();
        let mut data = img.into_rgba8().into_vec();
        for pixel in data.as_chunks_mut::<4>().0.iter_mut() {
            pixel.rotate_right(1);
        }
        Icon {
            width: width as i32,
            height: height as i32,
            data,
        }
    });

    pub(crate) struct TrayModel {
        tx: std::sync::mpsc::Sender<Command>,
        ctx: egui::Context,
        now_playing: String,
        playing: bool,
        hidden: bool,
        songs: Vec<RecentItem>,
        playlists: Vec<RecentItem>,
    }

    /// dbusmenu treats a lone `_` as an access-key marker. Double it so
    /// titles and playlist names show up verbatim.
    fn escape(label: &str) -> String {
        label.replace('_', "__")
    }

    fn item(
        label: String,
        tx: &std::sync::mpsc::Sender<Command>,
        ctx: &egui::Context,
        cmd: Command,
    ) -> StandardItem<TrayModel> {
        let tx = tx.clone();
        let ctx = ctx.clone();
        StandardItem {
            label,
            activate: Box::new(move |_| {
                let _ = tx.send(cmd.clone());
                // Wake `App::logic` even while the window is hidden.
                ctx.request_repaint();
            }),
            ..Default::default()
        }
    }

    fn disabled(label: &str) -> StandardItem<TrayModel> {
        StandardItem {
            label: label.to_owned(),
            enabled: false,
            ..Default::default()
        }
    }

    fn recents(
        label: &str,
        empty: &str,
        items: &[RecentItem],
        make: fn(String) -> Command,
        tx: &std::sync::mpsc::Sender<Command>,
        ctx: &egui::Context,
    ) -> MenuItem<TrayModel> {
        if items.is_empty() {
            return disabled(empty).into();
        }
        SubMenu {
            label: label.to_owned(),
            submenu: items
                .iter()
                .map(|r| item(escape(&r.label), tx, ctx, make(r.id.clone())).into())
                .collect(),
            ..Default::default()
        }
        .into()
    }

    impl TrayModel {
        pub(super) fn new(tx: std::sync::mpsc::Sender<Command>, ctx: egui::Context) -> Self {
            Self {
                tx,
                ctx,
                now_playing: String::new(),
                playing: false,
                hidden: false,
                songs: Vec::new(),
                playlists: Vec::new(),
            }
        }

        pub(super) fn apply(&mut self, snapshot: Snapshot) {
            self.now_playing = snapshot.now_playing;
            self.playing = snapshot.playing;
            self.hidden = snapshot.hidden;
            self.songs = snapshot.songs;
            self.playlists = snapshot.playlists;
        }

        fn header(&self) -> String {
            if self.now_playing.is_empty() {
                "Nothing playing".to_owned()
            } else {
                escape(&self.now_playing)
            }
        }

        #[cfg(test)]
        pub(super) fn labels(&self) -> Vec<String> {
            fn collect(items: Vec<MenuItem<TrayModel>>, out: &mut Vec<String>) {
                for entry in items {
                    match entry {
                        MenuItem::Standard(i) => out.push(i.label),
                        MenuItem::SubMenu(s) => {
                            out.push(s.label);
                            collect(s.submenu, out);
                        }
                        MenuItem::Separator => out.push("-".to_owned()),
                        other => out.push(format!("{other:?}")),
                    }
                }
            }
            let mut out = Vec::new();
            collect(self.menu(), &mut out);
            out
        }
    }

    impl KsniTray for TrayModel {
        fn id(&self) -> String {
            "com.xmreur.sonora".to_owned()
        }

        fn category(&self) -> Category {
            Category::ApplicationStatus
        }

        fn title(&self) -> String {
            "Sonora".to_owned()
        }

        fn icon_name(&self) -> String {
            "sonora".to_owned()
        }

        fn icon_pixmap(&self) -> Vec<Icon> {
            vec![TRAY_ICON.clone()]
        }

        fn tool_tip(&self) -> ToolTip {
            ToolTip {
                title: "Sonora".to_owned(),
                description: if self.now_playing.is_empty() {
                    "Apple Music".to_owned()
                } else {
                    self.now_playing.clone()
                },
                icon_name: "sonora".to_owned(),
                icon_pixmap: vec![TRAY_ICON.clone()],
            }
        }

        /// Left click: bring the window back (or raise it if it was only
        /// covered). Right click is handled by the host via `menu`.
        fn activate(&mut self, _x: i32, _y: i32) {
            let _ = self.tx.send(Command::Show);
            self.ctx.request_repaint();
        }

        fn menu(&self) -> Vec<MenuItem<Self>> {
            let tx = &self.tx;
            let ctx = &self.ctx;
            let mut out = vec![
                disabled(&self.header()).into(),
                item(
                    if self.playing { "Pause" } else { "Play" }.to_owned(),
                    tx,
                    ctx,
                    Command::PlayPause,
                )
                .into(),
                item("Previous".to_owned(), tx, ctx, Command::Previous).into(),
                item("Next".to_owned(), tx, ctx, Command::Next).into(),
                MenuItem::Separator,
                recents(
                    "Recent songs",
                    "No recent songs",
                    &self.songs,
                    Command::PlaySong,
                    tx,
                    ctx,
                ),
                recents(
                    "Recent playlists",
                    "No recent playlists",
                    &self.playlists,
                    Command::PlayPlaylist,
                    tx,
                    ctx,
                ),
                MenuItem::Separator,
            ];
            if self.hidden {
                out.push(item("Show Sonora".to_owned(), tx, ctx, Command::Show).into());
            } else {
                out.push(item("Minimize to tray".to_owned(), tx, ctx, Command::Minimize).into());
            }
            out.push(item("Quit Sonora".to_owned(), tx, ctx, Command::Quit).into());
            out
        }
    }
}

#[cfg(target_os = "linux")]
pub(crate) use linux::TrayModel;

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn menu_offers_transport_recent_and_window_commands() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut model = TrayModel::new(tx, egui::Context::default());
        model.apply(Snapshot {
            now_playing: "Song — Artist".to_owned(),
            playing: true,
            hidden: false,
            songs: vec![RecentItem {
                id: "i.1".to_owned(),
                label: "A song".to_owned(),
            }],
            playlists: vec![RecentItem {
                id: "p.1".to_owned(),
                label: "A playlist".to_owned(),
            }],
        });
        let labels = model.labels();
        assert!(labels.iter().any(|l| l == "Song — Artist"));
        assert!(labels.iter().any(|l| l == "Pause"));
        assert!(labels.contains(&"Previous".to_owned()));
        assert!(labels.contains(&"Next".to_owned()));
        assert!(labels.contains(&"Recent songs".to_owned()));
        assert!(labels.contains(&"A song".to_owned()));
        assert!(labels.contains(&"A playlist".to_owned()));
        assert!(labels.contains(&"Minimize to tray".to_owned()));
        assert!(labels.contains(&"Quit Sonora".to_owned()));
        assert!(!labels.iter().any(|l| l == "Show Sonora"));
    }

    #[test]
    fn hidden_window_menu_offers_show() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut model = TrayModel::new(tx, egui::Context::default());
        model.apply(Snapshot {
            hidden: true,
            ..Snapshot::default()
        });
        let labels = model.labels();
        assert!(labels.contains(&"Show Sonora".to_owned()));
        assert!(!labels.iter().any(|l| l == "Minimize to tray"));
        assert!(labels.contains(&"No recent songs".to_owned()));
    }
}
