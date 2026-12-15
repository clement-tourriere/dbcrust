//! The app's icons: Lucide (ISC license, lucide.dev) outlines on a 24-point
//! grid, drawn in `currentColor` so they take the colour of their element.
//! Rune's icon renderer reads `path`, `rect`, `circle`, `ellipse` and `line`;
//! polylines and polygons are written as paths.

use rune::Icon;

macro_rules! stroke {
    () => {
        r#" fill="none" stroke="currentColor" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round"/>"#
    };
}

macro_rules! lucide {
    ($(#[$doc:meta])* $name:ident, $id:literal, [$($el:literal),+ $(,)?]) => {
        $(#[$doc])*
        pub static $name: Icon = Icon {
            name: concat!("dbc-", $id),
            view: 24.0,
            body: concat!($($el, stroke!()),+),
        };
    };
}

lucide!(
    DATABASE,
    "database",
    [
        r#"<ellipse cx="12" cy="5" rx="9" ry="3""#,
        r#"<path d="M3 5V19A9 3 0 0 0 21 19V5""#,
        r#"<path d="M3 12A9 3 0 0 0 21 12""#,
    ]
);
lucide!(
    TABLE,
    "table",
    [
        r#"<path d="M12 3v18""#,
        r#"<rect width="18" height="18" x="3" y="3" rx="2""#,
        r#"<path d="M3 9h18""#,
        r#"<path d="M3 15h18""#,
    ]
);
lucide!(
    VIEW,
    "eye",
    [
        r#"<path d="M2.06 12.35a1 1 0 0 1 0-.7 10.75 10.75 0 0 1 19.88 0 1 1 0 0 1 0 .7 10.75 10.75 0 0 1-19.88 0""#,
        r#"<circle cx="12" cy="12" r="3""#,
    ]
);
lucide!(
    LAYERS,
    "layers",
    [
        r#"<path d="M12.83 2.18a2 2 0 0 0-1.66 0L2.6 6.08a1 1 0 0 0 0 1.83l8.58 3.91a2 2 0 0 0 1.66 0l8.58-3.9a1 1 0 0 0 0-1.83Z""#,
        r#"<path d="M22 17.65l-9.17 4.16a2 2 0 0 1-1.66 0L2 17.65""#,
        r#"<path d="M22 12.65l-9.17 4.16a2 2 0 0 1-1.66 0L2 12.65""#,
    ]
);
lucide!(
    GLOBE,
    "globe",
    [
        r#"<circle cx="12" cy="12" r="10""#,
        r#"<path d="M12 2a14.5 14.5 0 0 0 0 20 14.5 14.5 0 0 0 0-20""#,
        r#"<path d="M2 12h20""#,
    ]
);
lucide!(
    FILE_TEXT,
    "file-text",
    [
        r#"<path d="M15 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V7Z""#,
        r#"<path d="M14 2v4a2 2 0 0 0 2 2h4""#,
        r#"<path d="M10 9H8""#,
        r#"<path d="M16 13H8""#,
        r#"<path d="M16 17H8""#,
    ]
);
lucide!(
    FILE_PLUS,
    "file-plus",
    [
        r#"<path d="M15 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V7Z""#,
        r#"<path d="M14 2v4a2 2 0 0 0 2 2h4""#,
        r#"<path d="M9 15h6""#,
        r#"<path d="M12 18v-6""#,
    ]
);
lucide!(
    FOLDER,
    "folder",
    [
        r#"<path d="M20 20a2 2 0 0 0 2-2V8a2 2 0 0 0-2-2h-7.9a2 2 0 0 1-1.69-.9L9.6 3.9A2 2 0 0 0 7.93 3H4a2 2 0 0 0-2 2v13a2 2 0 0 0 2 2Z""#,
    ]
);
lucide!(
    FOLDER_OPEN,
    "folder-open",
    [
        r#"<path d="M6 14l1.5-2.9A2 2 0 0 1 9.24 10H20a2 2 0 0 1 1.94 2.5l-1.54 6a2 2 0 0 1-1.95 1.5H4a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h3.9a2 2 0 0 1 1.69.9l.81 1.2a2 2 0 0 0 1.67.9H18a2 2 0 0 1 2 2v2""#,
    ]
);
lucide!(
    SEARCH,
    "search",
    [
        r#"<circle cx="11" cy="11" r="8""#,
        r#"<path d="M21 21l-4.3-4.3""#,
    ]
);
lucide!(
    PLUS,
    "plus",
    [r#"<path d="M5 12h14""#, r#"<path d="M12 5v14""#,]
);
lucide!(
    X,
    "x",
    [r#"<path d="M18 6L6 18""#, r#"<path d="M6 6l12 12""#,]
);
lucide!(
    CHEVRON_RIGHT,
    "chevron-right",
    [r#"<path d="M9 18l6-6-6-6""#]
);
lucide!(CHEVRON_DOWN, "chevron-down", [r#"<path d="M6 9l6 6 6-6""#]);
lucide!(
    CHEVRON_LEFT,
    "chevron-left",
    [r#"<path d="M15 18l-6-6 6-6""#]
);
lucide!(
    CHEVRONS_UP_DOWN,
    "chevrons-up-down",
    [r#"<path d="M7 15l5 5 5-5""#, r#"<path d="M7 9l5-5 5 5""#,]
);
lucide!(
    PLAY,
    "play",
    [r#"<path d="M6 4.5v15a1 1 0 0 0 1.5.86l12-7.5a1 1 0 0 0 0-1.72l-12-7.5A1 1 0 0 0 6 4.5Z""#]
);
lucide!(
    PLAY_ALL,
    "fast-forward",
    [
        r#"<path d="M13 19l9-7-9-7z""#,
        r#"<path d="M2 19l9-7-9-7z""#,
    ]
);
lucide!(
    STOP,
    "square",
    [r#"<rect width="14" height="14" x="5" y="5" rx="2""#]
);
lucide!(
    REFRESH,
    "refresh-cw",
    [
        r#"<path d="M3 12a9 9 0 0 1 9-9 9.75 9.75 0 0 1 6.74 2.74L21 8""#,
        r#"<path d="M21 3v5h-5""#,
        r#"<path d="M21 12a9 9 0 0 1-9 9 9.75 9.75 0 0 1-6.74-2.74L3 16""#,
        r#"<path d="M8 16H3v5""#,
    ]
);
lucide!(
    COPY,
    "copy",
    [
        r#"<rect width="14" height="14" x="8" y="8" rx="2""#,
        r#"<path d="M4 16c-1.1 0-2-.9-2-2V4c0-1.1.9-2 2-2h10c1.1 0 2 .9 2 2""#,
    ]
);
lucide!(
    DOWNLOAD,
    "download",
    [
        r#"<path d="M21 15v4a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2v-4""#,
        r#"<path d="M7 10l5 5 5-5""#,
        r#"<path d="M12 15V3""#,
    ]
);
lucide!(
    SAVE,
    "save",
    [
        r#"<path d="M15.2 3a2 2 0 0 1 1.4.6l3.8 3.8a2 2 0 0 1 .6 1.4V19a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2z""#,
        r#"<path d="M17 21v-7a1 1 0 0 0-1-1H8a1 1 0 0 0-1 1v7""#,
        r#"<path d="M7 3v4a1 1 0 0 0 1 1h7""#,
    ]
);
lucide!(
    LOCK,
    "lock",
    [
        r#"<rect width="18" height="11" x="3" y="11" rx="2""#,
        r#"<path d="M7 11V7a5 5 0 0 1 10 0v4""#,
    ]
);
lucide!(
    PLUG,
    "plug-zap",
    [
        r#"<path d="M6.3 20.3a2.4 2.4 0 0 0 3.4 0L12 18l-6-6-2.3 2.3a2.4 2.4 0 0 0 0 3.4Z""#,
        r#"<path d="M2 22l3-3""#,
        r#"<path d="M7.5 13.5L10 11""#,
        r#"<path d="M10.5 16.5L13 14""#,
        r#"<path d="M18 3l-4 4h6l-4 4""#,
    ]
);
lucide!(
    UNPLUG,
    "unplug",
    [
        r#"<path d="M19 5l3-3""#,
        r#"<path d="M2 22l3-3""#,
        r#"<path d="M6.3 20.3a2.4 2.4 0 0 0 3.4 0L12 18l-6-6-2.3 2.3a2.4 2.4 0 0 0 0 3.4Z""#,
        r#"<path d="M7.5 13.5L10 11""#,
        r#"<path d="M10.5 16.5L13 14""#,
        r#"<path d="M12 6l6 6 2.3-2.3a2.4 2.4 0 0 0 0-3.4l-2.6-2.6a2.4 2.4 0 0 0-3.4 0Z""#,
    ]
);
lucide!(
    TERMINAL,
    "square-terminal",
    [
        r#"<path d="M7 11l2-2-2-2""#,
        r#"<path d="M11 13h4""#,
        r#"<rect width="18" height="18" x="3" y="3" rx="2""#,
    ]
);
lucide!(
    HISTORY,
    "history",
    [
        r#"<path d="M3 12a9 9 0 1 0 9-9 9.75 9.75 0 0 0-6.74 2.74L3 8""#,
        r#"<path d="M3 3v5h5""#,
        r#"<path d="M12 7v5l4 2""#,
    ]
);
lucide!(
    BOOKMARK,
    "bookmark",
    [r#"<path d="M19 21l-7-4-7 4V5a2 2 0 0 1 2-2h10a2 2 0 0 1 2 2v16z""#]
);
lucide!(
    KEY,
    "key-round",
    [
        r#"<path d="M2.59 17.41A2 2 0 0 0 2 18.83V21a1 1 0 0 0 1 1h3a1 1 0 0 0 1-1v-1a1 1 0 0 1 1-1h1a1 1 0 0 0 1-1v-1a1 1 0 0 1 1-1h.17a2 2 0 0 0 1.41-.59l.82-.81a6.5 6.5 0 1 0-4-4z""#,
        r#"<circle cx="16.5" cy="7.5" r=".5""#,
    ]
);
lucide!(
    CONTAINER,
    "container",
    [
        r#"<path d="M22 7.7c0-.6-.4-1.2-.8-1.5l-6.3-3.9a1.72 1.72 0 0 0-1.7 0l-10.3 6c-.5.2-.9.8-.9 1.4v6.6c0 .5.4 1.2.8 1.5l6.3 3.9a1.72 1.72 0 0 0 1.7 0l10.3-6c.5-.3.9-1 .9-1.5Z""#,
        r#"<path d="M10 21.9V14L2.1 9.1""#,
        r#"<path d="M10 14l11.9-6.9""#,
        r#"<path d="M14 19.8v-8.1""#,
        r#"<path d="M18 17.5V9.4""#,
    ]
);
lucide!(
    SHIELD,
    "shield-check",
    [
        r#"<path d="M20 13c0 5-3.5 7.5-7.66 8.95a1 1 0 0 1-.67-.01C7.5 20.5 4 18 4 13V6a1 1 0 0 1 1-1c2 0 4.5-1.2 6.24-2.72a1.17 1.17 0 0 1 1.52 0C14.51 3.81 17 5 19 5a1 1 0 0 1 1 1z""#,
        r#"<path d="M9 12l2 2 4-4""#,
    ]
);
lucide!(
    CIRCLE_CHECK,
    "circle-check",
    [
        r#"<circle cx="12" cy="12" r="10""#,
        r#"<path d="M9 12l2 2 4-4""#,
    ]
);
lucide!(
    CIRCLE_X,
    "circle-x",
    [
        r#"<circle cx="12" cy="12" r="10""#,
        r#"<path d="M15 9l-6 6""#,
        r#"<path d="M9 9l6 6""#,
    ]
);
lucide!(
    ALERT,
    "circle-alert",
    [
        r#"<circle cx="12" cy="12" r="10""#,
        r#"<path d="M12 8v4""#,
        r#"<path d="M12 16h.01""#,
    ]
);
lucide!(
    TRIANGLE_ALERT,
    "triangle-alert",
    [
        r#"<path d="M21.73 18l-8-14a2 2 0 0 0-3.48 0l-8 14A2 2 0 0 0 4 21h16a2 2 0 0 0 1.73-3""#,
        r#"<path d="M12 9v4""#,
        r#"<path d="M12 17h.01""#,
    ]
);
lucide!(
    INFO,
    "info",
    [
        r#"<circle cx="12" cy="12" r="10""#,
        r#"<path d="M12 16v-4""#,
        r#"<path d="M12 8h.01""#,
    ]
);
lucide!(
    BAN,
    "ban",
    [
        r#"<circle cx="12" cy="12" r="10""#,
        r#"<path d="M4.9 4.9l14.2 14.2""#,
    ]
);
lucide!(
    CLOCK,
    "clock",
    [
        r#"<circle cx="12" cy="12" r="10""#,
        r#"<path d="M12 6v6l4 2""#,
    ]
);
lucide!(
    TRASH,
    "trash",
    [
        r#"<path d="M3 6h18""#,
        r#"<path d="M19 6v14c0 1-1 2-2 2H7c-1 0-2-1-2-2V6""#,
        r#"<path d="M8 6V4c0-1 1-2 2-2h4c1 0 2 1 2 2v2""#,
        r#"<path d="M10 11v6""#,
        r#"<path d="M14 11v6""#,
    ]
);
lucide!(
    PENCIL,
    "pencil",
    [
        r#"<path d="M21.17 6.81a1 1 0 0 0-3.99-3.99L3.84 16.17a2 2 0 0 0-.5.83l-1.32 4.35a.5.5 0 0 0 .62.62l4.35-1.32a2 2 0 0 0 .83-.5z""#,
        r#"<path d="M15 5l4 4""#,
    ]
);
lucide!(
    MORE,
    "ellipsis",
    [
        r#"<circle cx="12" cy="12" r="1""#,
        r#"<circle cx="19" cy="12" r="1""#,
        r#"<circle cx="5" cy="12" r="1""#,
    ]
);
lucide!(
    FILTER,
    "funnel",
    [r#"<path d="M22 3H2l8 9.46V19l4 2v-8.54z""#]
);
lucide!(
    ARROW_UP,
    "arrow-up",
    [r#"<path d="M5 12l7-7 7 7""#, r#"<path d="M12 19V5""#,]
);
lucide!(
    ARROW_DOWN,
    "arrow-down",
    [r#"<path d="M12 5v14""#, r#"<path d="M19 12l-7 7-7-7""#,]
);
lucide!(
    ARROW_RIGHT,
    "arrow-right",
    [r#"<path d="M5 12h14""#, r#"<path d="M12 5l7 7-7 7""#,]
);
lucide!(
    SUN,
    "sun",
    [
        r#"<circle cx="12" cy="12" r="4""#,
        r#"<path d="M12 2v2""#,
        r#"<path d="M12 20v2""#,
        r#"<path d="M4.93 4.93l1.41 1.41""#,
        r#"<path d="M17.66 17.66l1.41 1.41""#,
        r#"<path d="M2 12h2""#,
        r#"<path d="M20 12h2""#,
        r#"<path d="M6.34 17.66l-1.41 1.41""#,
        r#"<path d="M19.07 4.93l-1.41 1.41""#,
    ]
);
lucide!(
    MOON,
    "moon",
    [r#"<path d="M12 3a6 6 0 0 0 9 9 9 9 0 1 1-9-9Z""#]
);
lucide!(
    COMMAND,
    "command",
    [r#"<path d="M15 6v12a3 3 0 1 0 3-3H6a3 3 0 1 0 3 3V6a3 3 0 1 0-3 3h12a3 3 0 1 0-3-3""#]
);
lucide!(
    SPARKLES,
    "sparkles",
    [
        r#"<path d="M9.94 15.5A2 2 0 0 0 8.5 14.06l-6.14-1.58a.5.5 0 0 1 0-.96L8.5 9.94A2 2 0 0 0 9.94 8.5l1.58-6.14a.5.5 0 0 1 .96 0L14.06 8.5A2 2 0 0 0 15.5 9.94l6.14 1.58a.5.5 0 0 1 0 .96L15.5 14.06a2 2 0 0 0-1.44 1.44l-1.58 6.14a.5.5 0 0 1-.96 0z""#,
    ]
);
lucide!(
    PLAN,
    "network",
    [
        r#"<rect x="16" y="16" width="6" height="6" rx="1""#,
        r#"<rect x="2" y="16" width="6" height="6" rx="1""#,
        r#"<rect x="9" y="2" width="6" height="6" rx="1""#,
        r#"<path d="M5 16v-3a1 1 0 0 1 1-1h12a1 1 0 0 1 1 1v3""#,
        r#"<path d="M12 12V8""#,
    ]
);
lucide!(
    GAUGE,
    "gauge",
    [
        r#"<path d="M12 14l4-4""#,
        r#"<path d="M3.34 19a10 10 0 1 1 17.32 0""#,
    ]
);
lucide!(
    TREE,
    "list-tree",
    [
        r#"<path d="M21 12h-8""#,
        r#"<path d="M21 6H8""#,
        r#"<path d="M21 18h-8""#,
        r#"<path d="M3 6v4c0 1.1.9 2 2 2h3""#,
        r#"<path d="M3 10v6c0 1.1.9 2 2 2h3""#,
    ]
);
lucide!(
    SERVER,
    "server",
    [
        r#"<rect width="20" height="8" x="2" y="2" rx="2""#,
        r#"<rect width="20" height="8" x="2" y="14" rx="2""#,
        r#"<path d="M6 6h.01""#,
        r#"<path d="M6 18h.01""#,
    ]
);
lucide!(
    LINK,
    "link",
    [
        r#"<path d="M10 13a5 5 0 0 0 7.54.54l3-3a5 5 0 0 0-7.07-7.07l-1.72 1.71""#,
        r#"<path d="M14 11a5 5 0 0 0-7.54-.54l-3 3a5 5 0 0 0 7.07 7.07l1.71-1.71""#,
    ]
);
lucide!(
    COLUMNS,
    "columns",
    [
        r#"<rect width="18" height="18" x="3" y="3" rx="2""#,
        r#"<path d="M9 3v18""#,
        r#"<path d="M15 3v18""#,
    ]
);
lucide!(
    HASH,
    "hash",
    [
        r#"<path d="M4 9h16""#,
        r#"<path d="M4 15h16""#,
        r#"<path d="M10 3L8 21""#,
        r#"<path d="M16 3l-2 18""#,
    ]
);
lucide!(
    HOME,
    "house",
    [
        r#"<path d="M15 21v-8a1 1 0 0 0-1-1h-4a1 1 0 0 0-1 1v8""#,
        r#"<path d="M3 10a2 2 0 0 1 .71-1.53l7-6a2 2 0 0 1 2.58 0l7 6A2 2 0 0 1 21 10v9a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2z""#,
    ]
);
lucide!(
    SETTINGS,
    "settings",
    [
        r#"<path d="M12.22 2h-.44a2 2 0 0 0-2 2v.18a2 2 0 0 1-1 1.73l-.43.25a2 2 0 0 1-2 0l-.15-.08a2 2 0 0 0-2.73.73l-.22.38a2 2 0 0 0 .73 2.73l.15.1a2 2 0 0 1 1 1.72v.51a2 2 0 0 1-1 1.74l-.15.09a2 2 0 0 0-.73 2.73l.22.38a2 2 0 0 0 2.73.73l.15-.08a2 2 0 0 1 2 0l.43.25a2 2 0 0 1 1 1.73V20a2 2 0 0 0 2 2h.44a2 2 0 0 0 2-2v-.18a2 2 0 0 1 1-1.73l.43-.25a2 2 0 0 1 2 0l.15.08a2 2 0 0 0 2.73-.73l.22-.39a2 2 0 0 0-.73-2.73l-.15-.08a2 2 0 0 1-1-1.74v-.5a2 2 0 0 1 1-1.74l.15-.09a2 2 0 0 0 .73-2.73l-.22-.38a2 2 0 0 0-2.73-.73l-.15.08a2 2 0 0 1-2 0l-.43-.25a2 2 0 0 1-1-1.73V4a2 2 0 0 0-2-2z""#,
        r#"<circle cx="12" cy="12" r="3""#,
    ]
);
lucide!(
    UNDO,
    "undo",
    [
        r#"<path d="M9 14L4 9l5-5""#,
        r#"<path d="M4 9h10.5a5.5 5.5 0 0 1 5.5 5.5a5.5 5.5 0 0 1-5.5 5.5H11""#,
    ]
);
lucide!(
    EXTERNAL,
    "external-link",
    [
        r#"<path d="M15 3h6v6""#,
        r#"<path d="M10 14L21 3""#,
        r#"<path d="M18 13v6a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V8a2 2 0 0 1 2-2h6""#,
    ]
);
lucide!(
    ENTER,
    "corner-down-left",
    [
        r#"<path d="M9 10l-5 5 5 5""#,
        r#"<path d="M20 4v7a4 4 0 0 1-4 4H4""#,
    ]
);
lucide!(
    BRACES,
    "braces",
    [
        r#"<path d="M8 3H7a2 2 0 0 0-2 2v5a2 2 0 0 1-2 2 2 2 0 0 1 2 2v5c0 1.1.9 2 2 2h1""#,
        r#"<path d="M16 21h1a2 2 0 0 0 2-2v-5c0-1.1.9-2 2-2a2 2 0 0 1-2-2V5a2 2 0 0 0-2-2h-1""#,
    ]
);
lucide!(
    BOOK,
    "book-open",
    [
        r#"<path d="M12 7v14""#,
        r#"<path d="M3 18a1 1 0 0 1-1-1V4a1 1 0 0 1 1-1h5a4 4 0 0 1 4 4 4 4 0 0 1 4-4h5a1 1 0 0 1 1 1v13a1 1 0 0 1-1 1h-6a3 3 0 0 0-3 3 3 3 0 0 0-3-3z""#,
    ]
);
lucide!(
    PANEL_LEFT,
    "panel-left",
    [
        r#"<rect width="18" height="18" x="3" y="3" rx="2""#,
        r#"<path d="M9 3v18""#,
    ]
);
lucide!(
    PANEL_RIGHT,
    "panel-right",
    [
        r#"<rect width="18" height="18" x="3" y="3" rx="2""#,
        r#"<path d="M15 3v18""#,
    ]
);
lucide!(
    ZAP,
    "zap",
    [
        r#"<path d="M4 14a1 1 0 0 1-.78-1.63l9.9-10.2a.5.5 0 0 1 .86.46l-1.92 6.02A1 1 0 0 0 13 10h7a1 1 0 0 1 .78 1.63l-9.9 10.2a.5.5 0 0 1-.86-.46l1.92-6.02A1 1 0 0 0 11 14z""#,
    ]
);
lucide!(
    HARD_DRIVE,
    "hard-drive",
    [
        r#"<path d="M22 12H2""#,
        r#"<path d="M5.45 5.11L2 12v6a2 2 0 0 0 2 2h16a2 2 0 0 0 2-2v-6l-3.45-6.89A2 2 0 0 0 16.76 4H7.24a2 2 0 0 0-1.79 1.11z""#,
        r#"<path d="M6 16h.01""#,
        r#"<path d="M10 16h.01""#,
    ]
);
lucide!(
    ROWS,
    "rows",
    [
        r#"<rect width="18" height="18" x="3" y="3" rx="2""#,
        r#"<path d="M3 12h18""#,
    ]
);
lucide!(
    WAND,
    "wand",
    [
        r#"<path d="M15 4V2""#,
        r#"<path d="M15 16v-2""#,
        r#"<path d="M8 9h2""#,
        r#"<path d="M20 9h2""#,
        r#"<path d="M17.8 11.8L19 13""#,
        r#"<path d="M15 9h.01""#,
        r#"<path d="M17.8 6.2L19 5""#,
        r#"<path d="M3 21l9-9""#,
        r#"<path d="M12.2 6.2L11 5""#,
    ]
);
lucide!(
    SIGMA,
    "sigma",
    [
        r#"<path d="M18 7V5a1 1 0 0 0-1-1H6.5a.5.5 0 0 0-.4.8l4.5 6a2 2 0 0 1 0 2.4l-4.5 6a.5.5 0 0 0 .4.8H17a1 1 0 0 0 1-1v-2""#
    ]
);
lucide!(
    KEYBOARD,
    "keyboard",
    [
        r#"<path d="M10 8h.01""#,
        r#"<path d="M12 12h.01""#,
        r#"<path d="M14 8h.01""#,
        r#"<path d="M16 12h.01""#,
        r#"<path d="M18 8h.01""#,
        r#"<path d="M6 8h.01""#,
        r#"<path d="M7 16h10""#,
        r#"<path d="M8 12h.01""#,
        r#"<rect width="20" height="16" x="2" y="4" rx="2""#,
    ]
);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_icon_closes_its_elements_and_has_a_unique_name() {
        let all = [
            &DATABASE,
            &TABLE,
            &VIEW,
            &LAYERS,
            &GLOBE,
            &FILE_TEXT,
            &FILE_PLUS,
            &FOLDER,
            &FOLDER_OPEN,
            &SEARCH,
            &PLUS,
            &X,
            &CHEVRON_RIGHT,
            &CHEVRON_DOWN,
            &CHEVRON_LEFT,
            &CHEVRONS_UP_DOWN,
            &PLAY,
            &PLAY_ALL,
            &STOP,
            &REFRESH,
            &COPY,
            &DOWNLOAD,
            &SAVE,
            &LOCK,
            &PLUG,
            &UNPLUG,
            &TERMINAL,
            &HISTORY,
            &BOOKMARK,
            &KEY,
            &CONTAINER,
            &SHIELD,
            &CIRCLE_CHECK,
            &CIRCLE_X,
            &ALERT,
            &TRIANGLE_ALERT,
            &INFO,
            &BAN,
            &CLOCK,
            &TRASH,
            &PENCIL,
            &MORE,
            &FILTER,
            &ARROW_UP,
            &ARROW_DOWN,
            &ARROW_RIGHT,
            &SUN,
            &MOON,
            &COMMAND,
            &SPARKLES,
            &PLAN,
            &GAUGE,
            &TREE,
            &SERVER,
            &LINK,
            &COLUMNS,
            &HASH,
            &HOME,
            &SETTINGS,
            &UNDO,
            &EXTERNAL,
            &ENTER,
            &BRACES,
            &BOOK,
            &PANEL_LEFT,
            &PANEL_RIGHT,
            &ZAP,
            &HARD_DRIVE,
            &ROWS,
            &WAND,
            &SIGMA,
            &KEYBOARD,
        ];
        let mut names = std::collections::HashSet::new();
        for icon in all {
            assert!(names.insert(icon.name), "{} is used twice", icon.name);
            assert_eq!(
                icon.body.matches('<').count(),
                icon.body.matches("/>").count(),
                "{}",
                icon.name
            );
        }
    }
}
