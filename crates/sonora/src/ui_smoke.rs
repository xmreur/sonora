//! Headless UI smoke test: boot the real `SonoraApp` inside an
//! `egui_kittest` harness and step it through its first frames.
//!
//! The sync tests in `player.rs` drive the engine without ever drawing a
//! pixel; this one runs the actual eframe app, so a panic in the layout
//! (a font that never loaded, a `None` the chrome assumes away, an input
//! widget with no accessible name, …) fails `cargo test` instead of the
//! first launch.

use crate::app::{ImBg, View};
use crate::player::tests::test_app;
use egui_kittest::kittest::{By, NodeT, Queryable};
use egui_kittest::Harness;
use shell::jam::{JamRole, Participant, PathKind};

#[test]
fn boots_the_real_app_and_renders() {
    // Isolated config dir + the same persistence lock the sync tests use.
    let test = test_app();
    let app = test.app; // partial move; `test._guard` lives to the end
    let mut harness = Harness::builder()
        .with_size(egui::vec2(1100.0, 720.0))
        // Catalog titles are live data: holiday emoji and CJK names are
        // normal content, and production draws tofu for a missing glyph
        // instead of crashing. Keep the smoke test on the same policy.
        .allow_missing_glyphs()
        .build_eframe(move |cc| {
            // Same context setup as `main` — fonts and theme install in
            // the CreationContext, before the first pass.
            crate::theme::apply(&cc.egui_ctx);
            app
        });

    // Bounded steps: the app keeps requesting repaints while its
    // animations run, so `Harness::run()` (run-until-settled) would never
    // finish. The accessibility check runs on every step: it panics if an
    // input widget has no accessible name.
    harness.run_steps(3);

    // Frames actually painted something (not just an empty pass).
    assert!(
        !harness.output().shapes.is_empty(),
        "the first frames painted nothing"
    );

    // Boot banner from `SonoraApp::new` made it into the activity log.
    let state = harness.state();
    assert!(
        state.activity.iter().any(|r| r.text.contains("egui shell")),
        "boot banner missing from the activity log"
    );

    // The chrome is queryable through the accessibility tree: the sidebar
    // nav and the top-bar search of the boot page. The queue pane starts
    // closed, so the only "Queue" label is the player-bar toggle.
    harness.get_by_label("Browse");
    harness.get_by_label("Settings");
    harness.get_by_label("Search");
    // Homepage storefront picker (Browse is the boot view).
    harness.get_by_label("Charts · Automatic");
    let queues: Vec<_> = harness
        .query_all(By::new().label("Queue"))
        .map(|n| format!("{:?}@{:?}", n.accesskit_node().role(), n.rect()))
        .collect();
    assert_eq!(
        queues.len(),
        1,
        "expected the player bar queue toggle, got {queues:?}"
    );
}

#[test]
fn dynamic_blended_fullscreen_falls_back_without_motion_art() {
    let test = test_app();
    let mut app = test.app;
    app.fullscreen = true;
    app.settings.immersive = true;
    app.settings.im_bg = ImBg::DynamicBlended;
    let mut harness = Harness::builder()
        .with_size(egui::vec2(1280.0, 720.0))
        .build_eframe(move |cc| {
            crate::theme::apply(&cc.egui_ctx);
            app
        });
    // No manifest is cached in the isolated config dir, so the Motion slot
    // stays empty and the mode must fall back to the still-cover layout.
    harness.run_steps(3);
    assert!(!harness.output().shapes.is_empty());
}

#[test]
fn jam_panel_renders_idle_connecting_and_live_states() {
    let test = test_app();
    let mut app = test.app;
    // Stay off Browse so live storefront holiday emojis cannot flake glyph checks.
    app.view = View::Files;
    app.settings.jam_open = true;
    app.jam.show_jam = true;
    let mut harness = Harness::builder()
        .with_size(egui::vec2(1180.0, 720.0))
        .build_eframe(move |cc| {
            crate::theme::apply(&cc.egui_ctx);
            app
        });

    // 1. Idle state
    harness.run_steps(3);
    harness.get_by_label("Start a Jam");
    harness.get_by_label("Join Jam");

    // 2. Connecting state
    harness.state_mut().jam.connecting = Some(JamRole::Host);
    harness.run_steps(3);
    harness.get_by_label("Cancel");

    // 3. Live host state with participants and notice
    {
        let st = harness.state_mut();
        st.jam.connecting = None;
        st.jam.role = Some(JamRole::Host);
        st.jam.peer_id = "host-1".into();
        st.jam.ticket = "sonora-jam:1:eyJhZGRyIjoiYWJjZGVmZ2hpamtsbW5vcHFyc3R1dnd4eXoifQ".into();
        st.jam.path = PathKind::Direct;
        st.jam.rtt_ms = Some(14);
        st.jam.participants = vec![
            Participant {
                peer_id: "host-1".into(),
                name: "Alice".into(),
                host: true,
            },
            Participant {
                peer_id: "guest-2".into(),
                name: "Bob".into(),
                host: false,
            },
        ];
    }
    harness.run_steps(3);
    harness.get_by_label("Copy invite code");
    harness.get_by_label("End Jam");
    harness.get_by_label("Remove Bob");

    // 4. Live guest state (with notice banner and Relayed path)
    {
        let st = harness.state_mut();
        st.jam.role = Some(JamRole::Guest);
        st.jam.peer_id = "guest-2".into();
        st.jam.path = PathKind::Relayed;
        st.jam.rtt_ms = Some(48);
        st.jam.guests_can_control = false;
        st.jam.notice = Some("Reconnecting…".into());
    }
    harness.run_steps(3);
    harness.get_by_label("Leave Jam");

    // 5. Queue tab during live jam shows the live banner cleanly
    {
        let st = harness.state_mut();
        st.jam.show_jam = false;
        st.settings.queue_open = true;
        st.settings.jam_open = false;
    }
    harness.run_steps(3);
    assert!(!harness.output().shapes.is_empty());
}

#[test]
fn search_history_popup_lists_played_songs() {
    let test = test_app();
    let mut app = test.app;
    // Home paints live chart titles in the bold face. A storefront holiday
    // emoji in one of those titles panics that face, and this test only
    // needs the top-bar search field.
    app.view = View::Search;
    app.search_history = vec![
        crate::store::SearchHistoryItem::Query {
            term: "blond".into(),
        },
        crate::store::SearchHistoryItem::Played {
            id: "s1".into(),
            title: "Nights".into(),
            artist: "Frank Ocean".into(),
            album: "Blonde".into(),
            duration_ms: Some(180_000),
            art: None,
            genres: vec!["R&B".into()],
        },
    ];
    let mut harness = Harness::builder()
        .with_size(egui::vec2(1100.0, 720.0))
        .build_eframe(move |cc| {
            crate::theme::apply(&cc.egui_ctx);
            app
        });
    harness.run_steps(2);
    harness.get(By::new().role(egui::Role::TextInput)).focus();
    harness.run_steps(2);
    harness.get_by_label("Clear search history");
    assert!(
        harness.query(By::new().label("blond")).is_none(),
        "search queries are not listed"
    );
    harness
        .get_by_label("Nights, Frank Ocean, Blonde, 3:00")
        .click();
    harness.run_steps(2);
    let state = harness.state();
    assert_eq!(
        state.player.queue.len(),
        1,
        "played history row starts that song"
    );
    let row = &state.player.queue[0];
    assert_eq!(row.item.id, "s1");
    assert_eq!(row.item.title.as_deref(), Some("Nights"));
    assert_eq!(row.item.artist.as_deref(), Some("Frank Ocean"));
    assert_eq!(row.album.as_deref(), Some("Blonde"));
    assert_eq!(row.duration_ms, Some(180_000));
    assert_eq!(row.genres, ["R&B"]);
    assert_eq!(state.player.index, Some(0));
}

#[test]
fn search_history_row_context_menu_queues_song() {
    let test = test_app();
    let mut app = test.app;
    app.view = View::Search;
    app.search_history = vec![crate::store::SearchHistoryItem::Played {
        id: "s1".into(),
        title: "Nights".into(),
        artist: "Frank Ocean".into(),
        album: "Blonde".into(),
        duration_ms: Some(180_000),
        art: None,
        genres: vec!["R&B".into()],
    }];
    let mut harness = Harness::builder()
        .with_size(egui::vec2(1100.0, 720.0))
        .build_eframe(move |cc| {
            crate::theme::apply(&cc.egui_ctx);
            app
        });
    harness.run_steps(2);
    harness.get(By::new().role(egui::Role::TextInput)).focus();
    harness.run_steps(2);
    harness
        .get_by_label("Nights, Frank Ocean, Blonde, 3:00")
        .click_secondary();
    harness.run_steps(2);
    harness.get_by_label("Add to queue").click();
    harness.run_steps(2);
    let state = harness.state();
    assert_eq!(state.player.queue.len(), 1);
    assert_eq!(state.player.queue[0].item.id, "s1");
    assert_eq!(state.player.queue[0].item.title.as_deref(), Some("Nights"));
}

#[test]
fn artist_page_plays_top_songs() {
    use apple_music_core::models::{Album, Artist, ArtistDetail, Track};

    let test = test_app();
    let mut app = test.app;
    app.view = View::Artist("a9".into());
    app.catalog.artist_id = "a9".into();
    app.catalog.artists.value = Some(ArtistDetail {
        artist: Artist {
            id: "a9".into(),
            name: "Singer".into(),
            genres: vec!["Pop".into(), "Music".into()],
            ..Default::default()
        },
        albums: vec![Album {
            id: "al1".into(),
            title: "Hits".into(),
            artist: "Singer".into(),
            track_count: Some(10),
            release_date: Some("2016-08-20".into()),
            ..Default::default()
        }],
        top_songs: vec![Track {
            id: "t1".into(),
            title: "Nights".into(),
            artist: "Singer".into(),
            album: "Hits".into(),
            duration_ms: Some(180_000),
            ..Default::default()
        }],
        similar: vec![Artist {
            id: "a2".into(),
            name: "Other".into(),
            genres: vec!["Pop".into()],
            ..Default::default()
        }],
        editorial: Some("A short note about the singer.".into()),
    });
    let mut harness = Harness::builder()
        .with_size(egui::vec2(1100.0, 800.0))
        .build_eframe(move |cc| {
            crate::theme::apply(&cc.egui_ctx);
            app
        });
    harness.run_steps(2);
    harness.get_by_label("Singer");
    harness.get_by_label("Pop");
    harness.get_by_label("1 album");
    harness.get_by_label("Top Songs");
    harness.get_by_label("Latest Release");
    harness.get_by_label("Discography");
    harness.get_by_label("Similar Artists");
    harness.get_by_label("A short note about the singer.");
    harness.get_by_label("Shuffle").click();
    harness.run_steps(2);
    let state = harness.state();
    assert_eq!(state.player.queue.len(), 1, "shuffle plays the top songs");
    assert_eq!(state.player.queue[0].item.id, "t1");
    assert_eq!(state.view, View::Artist("a9".into()));
}

#[test]
fn home_shows_chart_shelves() {
    use apple_music_core::models::{Album, Playlist, SearchResults, Track};

    let test = test_app();
    let mut app = test.app;
    app.view = View::Browse;
    app.catalog.charts.value = Some(SearchResults {
        tracks: (1..=5)
            .map(|n| Track {
                id: format!("t{n}"),
                title: format!("Song {n}"),
                artist: "Singer".into(),
                album: "Hits".into(),
                duration_ms: Some(180_000),
                ..Default::default()
            })
            .collect(),
        albums: vec![Album {
            id: "al1".into(),
            title: "Hits".into(),
            artist: "Singer".into(),
            ..Default::default()
        }],
        playlists: vec![Playlist {
            id: "pl1".into(),
            name: "Focus".into(),
            ..Default::default()
        }],
        ..Default::default()
    });
    let mut harness = Harness::builder()
        .with_size(egui::vec2(1100.0, 800.0))
        .allow_missing_glyphs()
        .build_eframe(move |cc| {
            crate::theme::apply(&cc.egui_ctx);
            app
        });
    harness.run_steps(2);
    harness.get_by_label("Home");
    harness.get_by_label("Top Albums");
    harness.get_by_label("Top Playlists");
    harness.get_by_label("Top Songs");
    harness.get_by_label("Charts · Automatic");
}

#[test]
fn storefront_picker_filters_and_selects() {
    use apple_music_core::models::SearchResults;

    let test = test_app();
    let mut app = test.app;
    app.view = View::Browse;
    // Seed charts so Home does not fetch the live catalog. A holiday title
    // in the bold face panics the test if that response paints.
    app.catalog.charts.value = Some(SearchResults::default());
    let mut harness = Harness::builder()
        .with_size(egui::vec2(1100.0, 800.0))
        .allow_missing_glyphs()
        .build_eframe(move |cc| {
            crate::theme::apply(&cc.egui_ctx);
            app
        });
    harness.run_steps(2);

    harness.get_by_label("Charts · Automatic").click();
    harness.run_steps(2);
    harness
        .get(By::new().predicate(|node| {
            node.data()
                .placeholder()
                .is_some_and(|hint| hint == "Search countries")
        }))
        .type_text("japan");
    harness.run_steps(2);

    assert!(
        harness.query_by_label("Germany").is_none(),
        "the country list should filter while typing"
    );
    assert!(harness.query_by_label("Automatic — your account").is_none());
    harness.get_by_label("Japan").click();
    harness.run_steps(2);

    assert_eq!(harness.state().settings.home_storefront, "jp");
    harness.get_by_label("Charts · Japan");
}

#[test]
fn settings_page_lists_the_main_sections() {
    let test = test_app();
    let mut app = test.app;
    app.view = View::Settings;
    // Home is not showing, but a live chart fetch can still paint a holiday
    // title in the bold face and panic this test.
    app.catalog.charts.value = Some(apple_music_core::models::SearchResults::default());
    let mut harness = Harness::builder()
        .with_size(egui::vec2(1100.0, 900.0))
        .build_eframe(move |cc| {
            crate::theme::apply(&cc.egui_ctx);
            app
        });
    harness.run_steps(2);
    for label in [
        "Account", "Library", "Screen", "General", "Keyboard", "Connect",
    ] {
        harness.get_by_label(label);
    }
    harness.get_by_label("Sign in with Apple Music");
    harness.get_by_label("Show advanced login");
    assert!(harness.query_by_label("Charts country").is_none());
    harness.get_by_label("Library").click();
    harness.run_steps(2);
    harness.get_by_label("Charts country");
    assert!(harness.query_by_label("Sign in with Apple Music").is_none());
    harness.get_by_label("Screen").click();
    harness.run_steps(2);
    harness.get_by_label("Show lyrics in fullscreen");
    harness.get_by_label("General").click();
    harness.run_steps(2);
    harness.get_by_label("Check for updates automatically");
    harness.get_by_label("Keyboard").click();
    harness.run_steps(2);
    harness.get_by_label("Play / pause");
    harness.get_by_label("Reset to defaults");
    harness.get_by_label("Connect").click();
    harness.run_steps(2);
    harness.get_by_label("Let guests control playback");
    harness.get_by_label("Notify when people join or leave");
    harness.get_by_label("Search");
}

#[test]
fn album_page_shuffles_tracks() {
    use apple_music_core::models::{Album, AlbumDetail, Track};

    let test = test_app();
    let mut app = test.app;
    app.view = View::Album("al1".into());
    app.catalog.album_id = "al1".into();
    app.catalog.albums.value = Some(AlbumDetail {
        album: Album {
            id: "al1".into(),
            title: "Blonde".into(),
            artist: "Frank Ocean".into(),
            release_date: Some("2016-08-20".into()),
            track_count: Some(10),
            ..Default::default()
        },
        tracks: vec![
            Track {
                id: "t1".into(),
                title: "Nights".into(),
                artist: "Frank Ocean".into(),
                album: "Blonde".into(),
                duration_ms: Some(180_000),
                genres: vec!["R&B".into()],
                ..Default::default()
            },
            Track {
                id: "t2".into(),
                title: "Ivy".into(),
                artist: "Frank Ocean".into(),
                album: "Blonde".into(),
                duration_ms: Some(120_000),
                genres: vec!["R&B".into()],
                ..Default::default()
            },
        ],
    });
    let mut harness = Harness::builder()
        .with_size(egui::vec2(1100.0, 800.0))
        .build_eframe(move |cc| {
            crate::theme::apply(&cc.egui_ctx);
            app
        });
    harness.run_steps(2);
    harness.get_by_label("ALBUM");
    harness.get_by_label("Blonde");
    harness.get_by_label("R&B · 2016 · 2 songs · 5 min");
    harness.get_by_label("Shuffle").click();
    harness.run_steps(2);
    let state = harness.state();
    let mut ids: Vec<String> = state
        .player
        .queue
        .iter()
        .map(|e| e.item.id.clone())
        .collect();
    ids.sort();
    assert_eq!(ids, ["t1".to_string(), "t2".to_string()]);
    assert_eq!(state.view, View::Album("al1".into()));
}

#[test]
fn playlist_page_shuffles_tracks() {
    use apple_music_core::models::{Playlist, PlaylistDetail, Track};

    let test = test_app();
    let mut app = test.app;
    app.view = View::Playlist("pl.1".into());
    app.catalog.playlist_id = "pl.1".into();
    app.catalog.playlist.value = Some(PlaylistDetail {
        playlist: Playlist {
            id: "pl.1".into(),
            name: "Night Drive".into(),
            description: Some("Late night.".into()),
            is_public: Some(true),
            ..Default::default()
        },
        tracks: vec![
            Track {
                id: "t1".into(),
                title: "Nights".into(),
                artist: "Frank Ocean".into(),
                duration_ms: Some(180_000),
                ..Default::default()
            },
            Track {
                id: "t2".into(),
                title: "Ivy".into(),
                artist: "Frank Ocean".into(),
                duration_ms: Some(120_000),
                ..Default::default()
            },
        ],
        ..Default::default()
    });
    let mut harness = Harness::builder()
        .with_size(egui::vec2(1100.0, 800.0))
        .build_eframe(move |cc| {
            crate::theme::apply(&cc.egui_ctx);
            app
        });
    harness.run_steps(2);
    harness.get_by_label("PLAYLIST");
    harness.get_by_label("Night Drive");
    harness.get_by_label("2 songs · 5 min · public");
    harness.get_by_label("Late night.");
    harness.get_by_label("Shuffle").click();
    harness.run_steps(2);
    let state = harness.state();
    let mut ids: Vec<String> = state
        .player
        .queue
        .iter()
        .map(|e| e.item.id.clone())
        .collect();
    ids.sort();
    assert_eq!(ids, ["t1".to_string(), "t2".to_string()]);
    assert_eq!(state.view, View::Playlist("pl.1".into()));
}
