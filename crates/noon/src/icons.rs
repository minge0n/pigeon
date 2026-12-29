use std::sync::OnceLock;

use gpui::{App, Hsla, IntoElement, RenderOnce, Styled, Transformation, Window, px, radians, svg};
use serde::{Deserialize, Serialize};

pub const ICON_MAX_SIZE_PX: f32 = 24.0;
pub const ICON_STROKE_WIDTH: f32 = 1.75;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum IconName {
    Inbox,
    Sun,
    Calendar,
    Layers,
    Ripple,
    Check,
    CheckCircle,
    Settings,
    Plus,
    Minus,
    Search,
    X,
    ChevronRight,
    ChevronDown,
    ChevronLeft,
    Flag,
    Link,
    Lock,
    Pin,
    Postpone,
    Trash,
    More,
    Scale,
    ArrowUp,
    Plug,
    Copy,
    Key,
    External,
    Timeline,
    List,
    Alert,
    Menu,
    ArrowRight,
    Hash,
    Logout,
    Download,
    Upload,
    Mail,
    Bolt,
    Play,
    Stop,
    Timer,
    CircleDashed,
    Grip,
    Folder,
    Archive,
    Undo,
    Redo,
    User,
    Shield,
    Keyboard,
    Home,
    PanelLeft,
    Moon,
    Monitor,
    ChevronsUpDown,
    ChevronUp,
    TrendingUp,
    TrendingDown,
    Target,
    Clock,
    Bell,
    Gauge,
    Activity,
    BarChart,
    ArrowUpRight,
    ArrowLeft,
    Info,
    AlertCircle,
    XCircle,
    Circle,
    ListChecks,
    Command,
    CalendarClock,
    Hourglass,
    ChevronsLeft,
    ChevronsRight,
    FileText,
    Board,
    Table,
    Help,
    SquarePen,
    Maximize,
    Sliders,
    Sort,
    Filter,
    Eye,
    EyeOff,
    Layout,
    UserPlus,
    Building,
    Share,
    Crown,
    Users,
    Grid,
    Smile,
    Camera,
    Image,
    Star,
    Paperclip,
    Reply,
    ReplyAll,
    Forward,
    VolumeOff,
    RefreshCw,
    Bold,
    Italic,
    Strikethrough,
    Code,
    ListOrdered,
    Quote,
    Google,
    Chat,
}

impl IconName {
    pub const ALL: [Self; 113] = [
        Self::Inbox,
        Self::Sun,
        Self::Calendar,
        Self::Layers,
        Self::Ripple,
        Self::Check,
        Self::CheckCircle,
        Self::Settings,
        Self::Plus,
        Self::Minus,
        Self::Search,
        Self::X,
        Self::ChevronRight,
        Self::ChevronDown,
        Self::ChevronLeft,
        Self::Flag,
        Self::Link,
        Self::Lock,
        Self::Pin,
        Self::Postpone,
        Self::Trash,
        Self::More,
        Self::Scale,
        Self::ArrowUp,
        Self::Plug,
        Self::Copy,
        Self::Key,
        Self::External,
        Self::Timeline,
        Self::List,
        Self::Alert,
        Self::Menu,
        Self::ArrowRight,
        Self::Hash,
        Self::Logout,
        Self::Download,
        Self::Upload,
        Self::Mail,
        Self::Bolt,
        Self::Play,
        Self::Stop,
        Self::Timer,
        Self::CircleDashed,
        Self::Grip,
        Self::Folder,
        Self::Archive,
        Self::Undo,
        Self::Redo,
        Self::User,
        Self::Shield,
        Self::Keyboard,
        Self::Home,
        Self::PanelLeft,
        Self::Moon,
        Self::Monitor,
        Self::ChevronsUpDown,
        Self::ChevronUp,
        Self::TrendingUp,
        Self::TrendingDown,
        Self::Target,
        Self::Clock,
        Self::Bell,
        Self::Gauge,
        Self::Activity,
        Self::BarChart,
        Self::ArrowUpRight,
        Self::ArrowLeft,
        Self::Info,
        Self::AlertCircle,
        Self::XCircle,
        Self::Circle,
        Self::ListChecks,
        Self::Command,
        Self::CalendarClock,
        Self::Hourglass,
        Self::ChevronsLeft,
        Self::ChevronsRight,
        Self::FileText,
        Self::Board,
        Self::Table,
        Self::Help,
        Self::SquarePen,
        Self::Maximize,
        Self::Sliders,
        Self::Sort,
        Self::Filter,
        Self::Eye,
        Self::EyeOff,
        Self::Layout,
        Self::UserPlus,
        Self::Building,
        Self::Share,
        Self::Crown,
        Self::Users,
        Self::Grid,
        Self::Smile,
        Self::Camera,
        Self::Image,
        Self::Star,
        Self::Paperclip,
        Self::Reply,
        Self::ReplyAll,
        Self::Forward,
        Self::VolumeOff,
        Self::RefreshCw,
        Self::Bold,
        Self::Italic,
        Self::Strikethrough,
        Self::Code,
        Self::ListOrdered,
        Self::Quote,
        Self::Google,
        Self::Chat,
    ];

    pub const fn index(self) -> usize {
        match self {
            Self::Inbox => 0,
            Self::Sun => 1,
            Self::Calendar => 2,
            Self::Layers => 3,
            Self::Ripple => 4,
            Self::Check => 5,
            Self::CheckCircle => 6,
            Self::Settings => 7,
            Self::Plus => 8,
            Self::Minus => 9,
            Self::Search => 10,
            Self::X => 11,
            Self::ChevronRight => 12,
            Self::ChevronDown => 13,
            Self::ChevronLeft => 14,
            Self::Flag => 15,
            Self::Link => 16,
            Self::Lock => 17,
            Self::Pin => 18,
            Self::Postpone => 19,
            Self::Trash => 20,
            Self::More => 21,
            Self::Scale => 22,
            Self::ArrowUp => 23,
            Self::Plug => 24,
            Self::Copy => 25,
            Self::Key => 26,
            Self::External => 27,
            Self::Timeline => 28,
            Self::List => 29,
            Self::Alert => 30,
            Self::Menu => 31,
            Self::ArrowRight => 32,
            Self::Hash => 33,
            Self::Logout => 34,
            Self::Download => 35,
            Self::Upload => 36,
            Self::Mail => 37,
            Self::Bolt => 38,
            Self::Play => 39,
            Self::Stop => 40,
            Self::Timer => 41,
            Self::CircleDashed => 42,
            Self::Grip => 43,
            Self::Folder => 44,
            Self::Archive => 45,
            Self::Undo => 46,
            Self::Redo => 47,
            Self::User => 48,
            Self::Shield => 49,
            Self::Keyboard => 50,
            Self::Home => 51,
            Self::PanelLeft => 52,
            Self::Moon => 53,
            Self::Monitor => 54,
            Self::ChevronsUpDown => 55,
            Self::ChevronUp => 56,
            Self::TrendingUp => 57,
            Self::TrendingDown => 58,
            Self::Target => 59,
            Self::Clock => 60,
            Self::Bell => 61,
            Self::Gauge => 62,
            Self::Activity => 63,
            Self::BarChart => 64,
            Self::ArrowUpRight => 65,
            Self::ArrowLeft => 66,
            Self::Info => 67,
            Self::AlertCircle => 68,
            Self::XCircle => 69,
            Self::Circle => 70,
            Self::ListChecks => 71,
            Self::Command => 72,
            Self::CalendarClock => 73,
            Self::Hourglass => 74,
            Self::ChevronsLeft => 75,
            Self::ChevronsRight => 76,
            Self::FileText => 77,
            Self::Board => 78,
            Self::Table => 79,
            Self::Help => 80,
            Self::SquarePen => 81,
            Self::Maximize => 82,
            Self::Sliders => 83,
            Self::Sort => 84,
            Self::Filter => 85,
            Self::Eye => 86,
            Self::EyeOff => 87,
            Self::Layout => 88,
            Self::UserPlus => 89,
            Self::Building => 90,
            Self::Share => 91,
            Self::Crown => 92,
            Self::Users => 93,
            Self::Grid => 94,
            Self::Smile => 95,
            Self::Camera => 96,
            Self::Image => 97,
            Self::Star => 98,
            Self::Paperclip => 99,
            Self::Reply => 100,
            Self::ReplyAll => 101,
            Self::Forward => 102,
            Self::VolumeOff => 103,
            Self::RefreshCw => 104,
            Self::Bold => 105,
            Self::Italic => 106,
            Self::Strikethrough => 107,
            Self::Code => 108,
            Self::ListOrdered => 109,
            Self::Quote => 110,
            Self::Google => 111,
            Self::Chat => 112,
        }
    }

    pub const fn slug(self) -> &'static str {
        match self {
            Self::Inbox => "inbox",
            Self::Sun => "sun",
            Self::Calendar => "calendar",
            Self::Layers => "layers",
            Self::Ripple => "ripple",
            Self::Check => "check",
            Self::CheckCircle => "check-circle",
            Self::Settings => "settings",
            Self::Plus => "plus",
            Self::Minus => "minus",
            Self::Search => "search",
            Self::X => "x",
            Self::ChevronRight => "chevron-right",
            Self::ChevronDown => "chevron-down",
            Self::ChevronLeft => "chevron-left",
            Self::Flag => "flag",
            Self::Link => "link",
            Self::Lock => "lock",
            Self::Pin => "pin",
            Self::Postpone => "postpone",
            Self::Trash => "trash",
            Self::More => "more",
            Self::Scale => "scale",
            Self::ArrowUp => "arrow-up",
            Self::Plug => "plug",
            Self::Copy => "copy",
            Self::Key => "key",
            Self::External => "external",
            Self::Timeline => "timeline",
            Self::List => "list",
            Self::Alert => "alert",
            Self::Menu => "menu",
            Self::ArrowRight => "arrow-right",
            Self::Hash => "hash",
            Self::Logout => "logout",
            Self::Download => "download",
            Self::Upload => "upload",
            Self::Mail => "mail",
            Self::Bolt => "bolt",
            Self::Play => "play",
            Self::Stop => "stop",
            Self::Timer => "timer",
            Self::CircleDashed => "circle-dashed",
            Self::Grip => "grip",
            Self::Folder => "folder",
            Self::Archive => "archive",
            Self::Undo => "undo",
            Self::Redo => "redo",
            Self::User => "user",
            Self::Shield => "shield",
            Self::Keyboard => "keyboard",
            Self::Home => "home",
            Self::PanelLeft => "panel-left",
            Self::Moon => "moon",
            Self::Monitor => "monitor",
            Self::ChevronsUpDown => "chevrons-up-down",
            Self::ChevronUp => "chevron-up",
            Self::TrendingUp => "trending-up",
            Self::TrendingDown => "trending-down",
            Self::Target => "target",
            Self::Clock => "clock",
            Self::Bell => "bell",
            Self::Gauge => "gauge",
            Self::Activity => "activity",
            Self::BarChart => "bar-chart",
            Self::ArrowUpRight => "arrow-up-right",
            Self::ArrowLeft => "arrow-left",
            Self::Info => "info",
            Self::AlertCircle => "alert-circle",
            Self::XCircle => "x-circle",
            Self::Circle => "circle",
            Self::ListChecks => "list-checks",
            Self::Command => "command",
            Self::CalendarClock => "calendar-clock",
            Self::Hourglass => "hourglass",
            Self::ChevronsLeft => "chevrons-left",
            Self::ChevronsRight => "chevrons-right",
            Self::FileText => "file-text",
            Self::Board => "board",
            Self::Table => "table",
            Self::Help => "help",
            Self::SquarePen => "square-pen",
            Self::Maximize => "maximize",
            Self::Sliders => "sliders",
            Self::Sort => "sort",
            Self::Filter => "filter",
            Self::Eye => "eye",
            Self::EyeOff => "eye-off",
            Self::Layout => "layout",
            Self::UserPlus => "user-plus",
            Self::Building => "building",
            Self::Share => "share",
            Self::Crown => "crown",
            Self::Users => "users",
            Self::Grid => "grid",
            Self::Smile => "smile",
            Self::Camera => "camera",
            Self::Image => "image",
            Self::Star => "star",
            Self::Paperclip => "paperclip",
            Self::Reply => "reply",
            Self::ReplyAll => "reply-all",
            Self::Forward => "forward",
            Self::VolumeOff => "volume-off",
            Self::RefreshCw => "refresh-cw",
            Self::Bold => "bold",
            Self::Italic => "italic",
            Self::Strikethrough => "strikethrough",
            Self::Code => "code",
            Self::ListOrdered => "list-ordered",
            Self::Quote => "quote",
            Self::Google => "google",
            Self::Chat => "chat",
        }
    }

    pub const fn asset_path(self) -> &'static str {
        match self {
            Self::Inbox => "noon/icons/inbox.svg",
            Self::Sun => "noon/icons/sun.svg",
            Self::Calendar => "noon/icons/calendar.svg",
            Self::Layers => "noon/icons/layers.svg",
            Self::Ripple => "noon/icons/ripple.svg",
            Self::Check => "noon/icons/check.svg",
            Self::CheckCircle => "noon/icons/check-circle.svg",
            Self::Settings => "noon/icons/settings.svg",
            Self::Plus => "noon/icons/plus.svg",
            Self::Minus => "noon/icons/minus.svg",
            Self::Search => "noon/icons/search.svg",
            Self::X => "noon/icons/x.svg",
            Self::ChevronRight => "noon/icons/chevron-right.svg",
            Self::ChevronDown => "noon/icons/chevron-down.svg",
            Self::ChevronLeft => "noon/icons/chevron-left.svg",
            Self::Flag => "noon/icons/flag.svg",
            Self::Link => "noon/icons/link.svg",
            Self::Lock => "noon/icons/lock.svg",
            Self::Pin => "noon/icons/pin.svg",
            Self::Postpone => "noon/icons/postpone.svg",
            Self::Trash => "noon/icons/trash.svg",
            Self::More => "noon/icons/more.svg",
            Self::Scale => "noon/icons/scale.svg",
            Self::ArrowUp => "noon/icons/arrow-up.svg",
            Self::Plug => "noon/icons/plug.svg",
            Self::Copy => "noon/icons/copy.svg",
            Self::Key => "noon/icons/key.svg",
            Self::External => "noon/icons/external.svg",
            Self::Timeline => "noon/icons/timeline.svg",
            Self::List => "noon/icons/list.svg",
            Self::Alert => "noon/icons/alert.svg",
            Self::Menu => "noon/icons/menu.svg",
            Self::ArrowRight => "noon/icons/arrow-right.svg",
            Self::Hash => "noon/icons/hash.svg",
            Self::Logout => "noon/icons/logout.svg",
            Self::Download => "noon/icons/download.svg",
            Self::Upload => "noon/icons/upload.svg",
            Self::Mail => "noon/icons/mail.svg",
            Self::Bolt => "noon/icons/bolt.svg",
            Self::Play => "noon/icons/play.svg",
            Self::Stop => "noon/icons/stop.svg",
            Self::Timer => "noon/icons/timer.svg",
            Self::CircleDashed => "noon/icons/circle-dashed.svg",
            Self::Grip => "noon/icons/grip.svg",
            Self::Folder => "noon/icons/folder.svg",
            Self::Archive => "noon/icons/archive.svg",
            Self::Undo => "noon/icons/undo.svg",
            Self::Redo => "noon/icons/redo.svg",
            Self::User => "noon/icons/user.svg",
            Self::Shield => "noon/icons/shield.svg",
            Self::Keyboard => "noon/icons/keyboard.svg",
            Self::Home => "noon/icons/home.svg",
            Self::PanelLeft => "noon/icons/panel-left.svg",
            Self::Moon => "noon/icons/moon.svg",
            Self::Monitor => "noon/icons/monitor.svg",
            Self::ChevronsUpDown => "noon/icons/chevrons-up-down.svg",
            Self::ChevronUp => "noon/icons/chevron-up.svg",
            Self::TrendingUp => "noon/icons/trending-up.svg",
            Self::TrendingDown => "noon/icons/trending-down.svg",
            Self::Target => "noon/icons/target.svg",
            Self::Clock => "noon/icons/clock.svg",
            Self::Bell => "noon/icons/bell.svg",
            Self::Gauge => "noon/icons/gauge.svg",
            Self::Activity => "noon/icons/activity.svg",
            Self::BarChart => "noon/icons/bar-chart.svg",
            Self::ArrowUpRight => "noon/icons/arrow-up-right.svg",
            Self::ArrowLeft => "noon/icons/arrow-left.svg",
            Self::Info => "noon/icons/info.svg",
            Self::AlertCircle => "noon/icons/alert-circle.svg",
            Self::XCircle => "noon/icons/x-circle.svg",
            Self::Circle => "noon/icons/circle.svg",
            Self::ListChecks => "noon/icons/list-checks.svg",
            Self::Command => "noon/icons/command.svg",
            Self::CalendarClock => "noon/icons/calendar-clock.svg",
            Self::Hourglass => "noon/icons/hourglass.svg",
            Self::ChevronsLeft => "noon/icons/chevrons-left.svg",
            Self::ChevronsRight => "noon/icons/chevrons-right.svg",
            Self::FileText => "noon/icons/file-text.svg",
            Self::Board => "noon/icons/board.svg",
            Self::Table => "noon/icons/table.svg",
            Self::Help => "noon/icons/help.svg",
            Self::SquarePen => "noon/icons/square-pen.svg",
            Self::Maximize => "noon/icons/maximize.svg",
            Self::Sliders => "noon/icons/sliders.svg",
            Self::Sort => "noon/icons/sort.svg",
            Self::Filter => "noon/icons/filter.svg",
            Self::Eye => "noon/icons/eye.svg",
            Self::EyeOff => "noon/icons/eye-off.svg",
            Self::Layout => "noon/icons/layout.svg",
            Self::UserPlus => "noon/icons/user-plus.svg",
            Self::Building => "noon/icons/building.svg",
            Self::Share => "noon/icons/share.svg",
            Self::Crown => "noon/icons/crown.svg",
            Self::Users => "noon/icons/users.svg",
            Self::Grid => "noon/icons/grid.svg",
            Self::Smile => "noon/icons/smile.svg",
            Self::Camera => "noon/icons/camera.svg",
            Self::Image => "noon/icons/image.svg",
            Self::Star => "noon/icons/star.svg",
            Self::Paperclip => "noon/icons/paperclip.svg",
            Self::Reply => "noon/icons/reply.svg",
            Self::ReplyAll => "noon/icons/reply-all.svg",
            Self::Forward => "noon/icons/forward.svg",
            Self::VolumeOff => "noon/icons/volume-off.svg",
            Self::RefreshCw => "noon/icons/refresh-cw.svg",
            Self::Bold => "noon/icons/bold.svg",
            Self::Italic => "noon/icons/italic.svg",
            Self::Strikethrough => "noon/icons/strikethrough.svg",
            Self::Code => "noon/icons/code.svg",
            Self::ListOrdered => "noon/icons/list-ordered.svg",
            Self::Quote => "noon/icons/quote.svg",
            Self::Google => "noon/icons/google.svg",
            Self::Chat => "noon/icons/chat.svg",
        }
    }

    pub fn from_asset_path(path: &str) -> Option<Self> {
        let slug = path.strip_prefix("noon/icons/")?.strip_suffix(".svg")?;
        Self::ALL.iter().copied().find(|icon| icon.slug() == slug)
    }

    pub const fn path_data(self) -> &'static str {
        match self {
            Self::Inbox => {
                "M3 13h5l1.5 2.5h5L16 13h5M5.5 5h13l2.5 8v5a1 1 0 0 1-1 1H4a1 1 0 0 1-1-1v-5l2.5-8Z"
            }
            Self::Sun => {
                "M12 4V2.5M12 21.5V20M4 12H2.5M21.5 12H20M6.3 6.3 5.2 5.2M18.8 18.8l-1.1-1.1M6.3 17.7l-1.1 1.1M18.8 5.2l-1.1 1.1M16 12a4 4 0 1 1-8 0 4 4 0 0 1 8 0Z"
            }
            Self::Calendar => {
                "M4 9h16M8 3v3M16 3v3M5 5.5h14a1 1 0 0 1 1 1V19a1 1 0 0 1-1 1H5a1 1 0 0 1-1-1V6.5a1 1 0 0 1 1-1Z"
            }
            Self::Layers => "m12 3 9 5-9 5-9-5 9-5ZM3 13l9 5 9-5",
            Self::Ripple => "M3 12h3l2.5-6 4 12 3-9 1.5 3H21",
            Self::Check => "m5 12.5 4.5 4.5L19 7.5",
            Self::CheckCircle => "M8.5 12.5 11 15l4.5-5.5M21 12a9 9 0 1 1-18 0 9 9 0 0 1 18 0Z",
            Self::Settings => {
                "M12 15a3 3 0 1 0 0-6 3 3 0 0 0 0 6ZM19.4 13.5a7.6 7.6 0 0 0 0-3l2-1.6-2-3.4-2.4 1a7.5 7.5 0 0 0-2.6-1.5L14 2.5h-4l-.4 2.5A7.5 7.5 0 0 0 7 6.5l-2.4-1-2 3.4 2 1.6a7.6 7.6 0 0 0 0 3l-2 1.6 2 3.4 2.4-1a7.5 7.5 0 0 0 2.6 1.5l.4 2.5h4l.4-2.5a7.5 7.5 0 0 0 2.6-1.5l2.4 1 2-3.4-2-1.6Z"
            }
            Self::Plus => "M12 5v14M5 12h14",
            Self::Minus => "M5 12h14",
            Self::Search => "m20 20-4.5-4.5M17 10.5a6.5 6.5 0 1 1-13 0 6.5 6.5 0 0 1 13 0Z",
            Self::X => "M6 6l12 12M18 6 6 18",
            Self::ChevronRight => "m9.5 6 6 6-6 6",
            Self::ChevronDown => "m6 9.5 6 6 6-6",
            Self::ChevronLeft => "m14.5 6-6 6 6 6",
            Self::Flag => "M5 21V4M5 4h11l-2 4 2 4H5",
            Self::Link => {
                "M10 14a4 4 0 0 0 5.7 0l3-3a4 4 0 0 0-5.7-5.7l-1 1M14 10a4 4 0 0 0-5.7 0l-3 3a4 4 0 0 0 5.7 5.7l1-1"
            }
            Self::Lock => {
                "M7 11V8a5 5 0 0 1 10 0v3M6 11h12a1 1 0 0 1 1 1v8a1 1 0 0 1-1 1H6a1 1 0 0 1-1-1v-8a1 1 0 0 1 1-1Z"
            }
            Self::Pin => "M9 4h6l-1 6 3 3H7l3-3-1-6ZM12 13v8",
            Self::Postpone => "M12 8v4l2.5 2.5M3.5 12a8.5 8.5 0 1 0 2.5-6M3 3.5V8h4.5",
            Self::Trash => {
                "M4 7h16M10 11v6M14 11v6M6 7l1 12a2 2 0 0 0 2 2h6a2 2 0 0 0 2-2l1-12M9 7V4h6v3"
            }
            Self::More => {
                "M5.4 12a.6.6 0 1 0 1.2 0a.6.6 0 1 0-1.2 0ZM11.4 12a.6.6 0 1 0 1.2 0a.6.6 0 1 0-1.2 0ZM17.4 12a.6.6 0 1 0 1.2 0a.6.6 0 1 0-1.2 0Z"
            }
            Self::Scale => {
                "m16 16 3-8 3 8c-.87.65-1.92 1-3 1s-2.13-.35-3-1ZM2 16l3-8 3 8c-.87.65-1.92 1-3 1s-2.13-.35-3-1ZM7 21h10M12 3v18M3 7h2c2 0 5-1 7-2 2 1 5 2 7 2h2"
            }
            Self::ArrowUp => "M12 19V5M5.5 11.5 12 5l6.5 6.5",
            Self::Plug => "M12 22v-5M9 8V2M15 8V2M18 8v5a4 4 0 0 1-4 4h-4a4 4 0 0 1-4-4V8Z",
            Self::Copy => {
                "M9 9h10a1 1 0 0 1 1 1v10a1 1 0 0 1-1 1H9a1 1 0 0 1-1-1V10a1 1 0 0 1 1-1ZM5 15H4a1 1 0 0 1-1-1V4a1 1 0 0 1 1-1h10a1 1 0 0 1 1 1v1"
            }
            Self::Key => {
                "M15.5 7.5a3 3 0 1 1-6 0 3 3 0 0 1 6 0ZM10.3 10 3 17.3V21h3.7l.8-.8V18h2.2v-2.2h2.2L14 13.7"
            }
            Self::External => {
                "M14 4h6v6M20 4l-9 9M18 14v5a1 1 0 0 1-1 1H5a1 1 0 0 1-1-1V7a1 1 0 0 1 1-1h5"
            }
            Self::Timeline => "M4 6h9M8 12h10M6 18h7M4 3v18",
            Self::List => "M9 6h11M9 12h11M9 18h11M4.5 6h.01M4.5 12h.01M4.5 18h.01",
            Self::Alert => {
                "M12 9v4M12 17h.01M10.3 3.9 2.4 17.5A2 2 0 0 0 4.1 20.5h15.8a2 2 0 0 0 1.7-3L13.7 3.9a2 2 0 0 0-3.4 0Z"
            }
            Self::Menu => "M4 6h16M4 12h16M4 18h16",
            Self::ArrowRight => "M5 12h14M13 6l6 6-6 6",
            Self::Hash => "M5 9h14M5 15h14M10 4 8 20M16 4l-2 16",
            Self::Logout => "M15 4h3a2 2 0 0 1 2 2v12a2 2 0 0 1-2 2h-3M10 17l5-5-5-5M15 12H4",
            Self::Download => "M12 4v11M7 10l5 5 5-5M5 20h14",
            Self::Upload => "M12 15V4M7 9l5-5 5 5M5 20h14",
            Self::Mail => {
                "M4 5.5h16a1 1 0 0 1 1 1v11a1 1 0 0 1-1 1H4a1 1 0 0 1-1-1v-11a1 1 0 0 1 1-1ZM3.5 7l8.5 6 8.5-6"
            }
            Self::Bolt => "M13 3 5 13.5h6L10 21l8-10.5h-6L13 3Z",
            Self::Play => "M8 5.5v13l10-6.5-10-6.5Z",
            Self::Stop => "M7 6h10a1 1 0 0 1 1 1v10a1 1 0 0 1-1 1H7a1 1 0 0 1-1-1V7a1 1 0 0 1 1-1Z",
            Self::Timer => {
                "M10 2.5h4M12 2.5V5M19 7l1.5-1.5M20 13a8 8 0 1 1-16 0 8 8 0 0 1 16 0ZM12 9v4l2.5 1.5"
            }
            Self::CircleDashed => {
                "M12 3a9 9 0 0 1 4.5 1.2M20.8 10.5a9 9 0 0 1-.6 5.1M16.5 19.8A9 9 0 0 1 12 21M7.5 19.8a9 9 0 0 1-3.3-3.3M3.2 10.5A9 9 0 0 1 7.5 4.2"
            }
            Self::Grip => "M9 6h.01M15 6h.01M9 12h.01M15 12h.01M9 18h.01M15 18h.01",
            Self::Folder => {
                "M3 7a1 1 0 0 1 1-1h5l2 2.5h9a1 1 0 0 1 1 1V18a1 1 0 0 1-1 1H4a1 1 0 0 1-1-1V7Z"
            }
            Self::Archive => "M3 5h18v4H3zM5 9v10h14V9M10 13h4",
            Self::Undo => "M9 14 4 9l5-5M4 9h10.5a5.5 5.5 0 0 1 0 11H11",
            Self::Redo => "m15 14 5-5-5-5M20 9H9.5a5.5 5.5 0 0 0 0 11H13",
            Self::User => "M12 12a4 4 0 1 0 0-8 4 4 0 0 0 0 8ZM4 21a8 8 0 0 1 16 0",
            Self::Shield => "M12 3 4.5 6v5.5c0 4.5 3.2 8.3 7.5 9.5 4.3-1.2 7.5-5 7.5-9.5V6L12 3Z",
            Self::Keyboard => "M3 6.5h18v11H3zM7 10h.01M11 10h.01M15 10h.01M7 14h10",
            Self::Home => {
                "M15 21v-7a1 1 0 0 0-1-1h-4a1 1 0 0 0-1 1v7M3 10a2 2 0 0 1 .7-1.5l7-6a2 2 0 0 1 2.6 0l7 6A2 2 0 0 1 21 10v9a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2v-9Z"
            }
            Self::PanelLeft => {
                "M5 3h14a2 2 0 0 1 2 2v14a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2ZM9 3v18"
            }
            Self::Moon => "M12 3a6 6 0 0 0 9 9 9 9 0 1 1-9-9Z",
            Self::Monitor => {
                "M4 3h16a2 2 0 0 1 2 2v10a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2ZM8 21h8M12 17v4"
            }
            Self::ChevronsUpDown => "m7 15 5 5 5-5M7 9l5-5 5 5",
            Self::ChevronUp => "m6 14.5 6-6 6 6",
            Self::TrendingUp => "M22 7l-8.5 8.5-5-5L2 17M16 7h6v6",
            Self::TrendingDown => "M22 17l-8.5-8.5-5 5L2 7M16 17h6v-6",
            Self::Target => {
                "M22 12a10 10 0 1 1-20 0 10 10 0 0 1 20 0ZM18 12a6 6 0 1 1-12 0 6 6 0 0 1 12 0ZM14 12a2 2 0 1 1-4 0 2 2 0 0 1 4 0Z"
            }
            Self::Clock => "M21 12a9 9 0 1 1-18 0 9 9 0 0 1 18 0ZM12 7v5l3 2",
            Self::Bell => "M6 8a6 6 0 0 1 12 0c0 7 3 9 3 9H3s3-2 3-9M10.3 21a1.94 1.94 0 0 0 3.4 0",
            Self::Gauge => "m12 14 4-4M3.34 19a10 10 0 1 1 17.32 0",
            Self::Activity => "M22 12h-4l-3 9L9 3l-3 9H2",
            Self::BarChart => "M3 3v16a2 2 0 0 0 2 2h16M18 17V9M13 17V5M8 17v-3",
            Self::ArrowUpRight => "M7 7h10v10M7 17 17 7",
            Self::ArrowLeft => "M19 12H5M11 18l-6-6 6-6",
            Self::Info => "M21 12a9 9 0 1 1-18 0 9 9 0 0 1 18 0ZM12 16v-4M12 8h.01",
            Self::AlertCircle => "M21 12a9 9 0 1 1-18 0 9 9 0 0 1 18 0ZM12 8v4M12 16h.01",
            Self::XCircle => "M21 12a9 9 0 1 1-18 0 9 9 0 0 1 18 0ZM15 9l-6 6M9 9l6 6",
            Self::Circle => "M21 12a9 9 0 1 1-18 0 9 9 0 0 1 18 0Z",
            Self::ListChecks => "m3 17 2 2 4-4M3 7l2 2 4-4M13 6h8M13 12h8M13 18h8",
            Self::Command => {
                "M15 6v12a3 3 0 1 0 3-3H6a3 3 0 1 0 3 3V6a3 3 0 1 0-3 3h12a3 3 0 1 0-3-3"
            }
            Self::CalendarClock => {
                "M20 11V6.5a1 1 0 0 0-1-1H5a1 1 0 0 0-1 1V19a1 1 0 0 0 1 1h6M4 9h16M8 3v3M16 3v3M17.5 14v3.5l2 1.5M22 17.5a4.5 4.5 0 1 1-9 0 4.5 4.5 0 0 1 9 0Z"
            }
            Self::Hourglass => {
                "M6 3h12M6 21h12M7 3v3.5a5 5 0 0 0 2.5 4.3L12 12l2.5-1.2A5 5 0 0 0 17 6.5V3M7 21v-3.5a5 5 0 0 1 2.5-4.3L12 12l2.5 1.2a5 5 0 0 1 2.5 4.3V21"
            }
            Self::ChevronsLeft => "m11 17-5-5 5-5M18 17l-5-5 5-5",
            Self::ChevronsRight => "m6 17 5-5-5-5M13 17l5-5-5-5",
            Self::FileText => {
                "M14 3H6.5A1.5 1.5 0 0 0 5 4.5v15A1.5 1.5 0 0 0 6.5 21h11a1.5 1.5 0 0 0 1.5-1.5V8l-5-5ZM14 3v5h5M9 13h6M9 17h4"
            }
            Self::Board => {
                "M5 4h3a1 1 0 0 1 1 1v14a1 1 0 0 1-1 1H5a1 1 0 0 1-1-1V5a1 1 0 0 1 1-1ZM11 4h2a1 1 0 0 1 1 1v8a1 1 0 0 1-1 1h-2a1 1 0 0 1-1-1V5a1 1 0 0 1 1-1ZM16 4h3a1 1 0 0 1 1 1v11a1 1 0 0 1-1 1h-3a1 1 0 0 1-1-1V5a1 1 0 0 1 1-1Z"
            }
            Self::Table => {
                "M4.5 4h15a.5.5 0 0 1 .5.5v15a.5.5 0 0 1-.5.5h-15a.5.5 0 0 1-.5-.5v-15a.5.5 0 0 1 .5-.5ZM4 9.5h16M4 14.75h16M9.5 9.5V20"
            }
            Self::Help => {
                "M21 12a9 9 0 1 1-18 0 9 9 0 0 1 18 0ZM9.6 9.4a2.5 2.5 0 1 1 3.4 2.4c-.6.3-1 .8-1 1.5v.4M12 16.8h.01"
            }
            Self::SquarePen => {
                "M12 4H6a2 2 0 0 0-2 2v12a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2v-6M18.4 2.6a2 2 0 0 1 2.9 2.9L12 14.8l-4 1 1-4 9.4-9.2Z"
            }
            Self::Maximize => "M15 3h6v6M9 21H3v-6M21 3l-7 7M3 21l7-7",
            Self::Sliders => "M4 7h9M17 7h3M4 17h3M11 17h9M15 5v4M9 15v4",
            Self::Sort => "M7 4v16M3.5 7.5 7 4l3.5 3.5M17 20V4M13.5 16.5 17 20l3.5-3.5",
            Self::Filter => "M4 6h16M7 12h10M10 18h4",
            Self::Eye => {
                "M2.5 12S6 5.5 12 5.5 21.5 12 21.5 12 18 18.5 12 18.5 2.5 12 2.5 12ZM12 14.75a2.75 2.75 0 1 0 0-5.5 2.75 2.75 0 0 0 0 5.5Z"
            }
            Self::EyeOff => {
                "M3 3l18 18M10.6 5.6c.45-.07.92-.1 1.4-.1 6 0 9.5 6.5 9.5 6.5a17.6 17.6 0 0 1-2.7 3.6M6.6 6.6C3.9 8.3 2.5 12 2.5 12S6 18.5 12 18.5c1.8 0 3.4-.6 4.8-1.4M10 10a2.75 2.75 0 0 0 4 4"
            }
            Self::Layout => {
                "M5 4h4a1 1 0 0 1 1 1v6a1 1 0 0 1-1 1H5a1 1 0 0 1-1-1V5a1 1 0 0 1 1-1ZM15 4h4a1 1 0 0 1 1 1v2a1 1 0 0 1-1 1h-4a1 1 0 0 1-1-1V5a1 1 0 0 1 1-1ZM15 12h4a1 1 0 0 1 1 1v6a1 1 0 0 1-1 1h-4a1 1 0 0 1-1-1v-6a1 1 0 0 1 1-1ZM5 16h4a1 1 0 0 1 1 1v2a1 1 0 0 1-1 1H5a1 1 0 0 1-1-1v-2a1 1 0 0 1 1-1Z"
            }
            Self::UserPlus => {
                "M14.5 20v-1.5A3.5 3.5 0 0 0 11 15H6a3.5 3.5 0 0 0-3.5 3.5V20M8.5 11a3.5 3.5 0 1 0 0-7 3.5 3.5 0 0 0 0 7ZM19 8v6M22 11h-6"
            }
            Self::Building => {
                "M4.5 21V4.5a1 1 0 0 1 1-1h8a1 1 0 0 1 1 1V21M14.5 9h4a1 1 0 0 1 1 1v11M3 21h18M8 7.5h3M8 11.5h3M8 15.5h3"
            }
            Self::Share => "M12 3.5v11M8 7.5l4-4 4 4M5.5 12v6.5a1 1 0 0 0 1 1h11a1 1 0 0 0 1-1V12",
            Self::Crown => "M3.5 8l4.25 3.75L12 5l4.25 6.75L20.5 8l-1.75 10.5H5.25L3.5 8Z",
            Self::Users => {
                "M16 20v-1.5a3.5 3.5 0 0 0-3.5-3.5h-5A3.5 3.5 0 0 0 4 18.5V20M10 11a3.5 3.5 0 1 0 0-7 3.5 3.5 0 0 0 0 7ZM20 20v-1.5a3.5 3.5 0 0 0-2.5-3.35M15.5 4.15a3.5 3.5 0 0 1 0 6.7"
            }
            Self::Grid => {
                "M5 4h4a1 1 0 0 1 1 1v4a1 1 0 0 1-1 1H5a1 1 0 0 1-1-1V5a1 1 0 0 1 1-1ZM15 4h4a1 1 0 0 1 1 1v4a1 1 0 0 1-1 1h-4a1 1 0 0 1-1-1V5a1 1 0 0 1 1-1ZM5 14h4a1 1 0 0 1 1 1v4a1 1 0 0 1-1 1H5a1 1 0 0 1-1-1v-4a1 1 0 0 1 1-1ZM15 14h4a1 1 0 0 1 1 1v4a1 1 0 0 1-1 1h-4a1 1 0 0 1-1-1v-4a1 1 0 0 1 1-1Z"
            }
            Self::Smile => {
                "M21 12a9 9 0 1 1-18 0 9 9 0 0 1 18 0ZM8.5 14.5s1.3 2 3.5 2 3.5-2 3.5-2M9 9.5h.01M15 9.5h.01"
            }
            Self::Camera => {
                "M4 8.5a1.5 1.5 0 0 1 1.5-1.5h2l1.5-2h6l1.5 2h2A1.5 1.5 0 0 1 20 8.5v9a1.5 1.5 0 0 1-1.5 1.5h-13A1.5 1.5 0 0 1 4 17.5v-9ZM15.5 12.5a3.5 3.5 0 1 1-7 0 3.5 3.5 0 0 1 7 0Z"
            }
            Self::Image => {
                "M5 4.5h14a1 1 0 0 1 1 1v13a1 1 0 0 1-1 1H5a1 1 0 0 1-1-1v-13a1 1 0 0 1 1-1ZM4 16l4.5-4.5 4 4 2.5-2.5L20 18M16 9a1 1 0 1 1-2 0 1 1 0 0 1 2 0Z"
            }
            Self::Star => {
                "M12 3.5l2.7 5.5 6.1.9-4.4 4.3 1 6-5.4-2.8-5.4 2.8 1-6-4.4-4.3 6.1-.9L12 3.5Z"
            }
            Self::Paperclip => {
                "M20.5 11.2 12 19.7a5 5 0 0 1-7.1-7.1l8.5-8.5a3.3 3.3 0 0 1 4.7 4.7l-8.5 8.5a1.65 1.65 0 0 1-2.3-2.3l7.8-7.8"
            }
            Self::Reply => "M9 17 4 12l5-5M20 18v-2a4 4 0 0 0-4-4H4",
            Self::ReplyAll => "M7 17 2 12l5-5M12 17l-5-5 5-5M22 18v-2a4 4 0 0 0-4-4H7",
            Self::Forward => "m15 17 5-5-5-5M4 18v-2a4 4 0 0 1 4-4h12",
            Self::VolumeOff => "M11 5 6 9H3v6h3l5 4V5ZM22 9l-6 6M16 9l6 6",
            Self::RefreshCw => {
                "M3 12a9 9 0 0 1 9-9 9.75 9.75 0 0 1 6.74 2.74L21 8M21 3v5h-5M21 12a9 9 0 0 1-9 9 9.75 9.75 0 0 1-6.74-2.74L3 16M8 16H3v5"
            }
            Self::Bold => "M7 5h6a3.5 3.5 0 0 1 0 7H7V5ZM7 12h7a3.5 3.5 0 0 1 0 7H7v-7Z",
            Self::Italic => "M10 5h7M7 19h7M14 5l-4 14",
            Self::Strikethrough => {
                "M16 5h-5.5A3.2 3.2 0 0 0 7.6 9.6M14 12a3.5 3.5 0 0 1 0 7H7M4 12h16"
            }
            Self::Code => "m16 17 5-5-5-5M8 7l-5 5 5 5",
            Self::ListOrdered => {
                "M10 6h10M10 12h10M10 18h10M4 4.5h1V9M4 9h2M6 19H4c0-1.2 2-1.8 2-3a1.1 1.1 0 0 0-2-.6"
            }
            Self::Quote => "M4 6h13M9 12h11M9 18h11M4.5 12v6",
            Self::Google => "M18 6a8.5 8.5 0 1 0 2.5 6H12.5",
            Self::Chat => {
                "M6 4.5h12a2 2 0 0 1 2 2v8a2 2 0 0 1-2 2h-6.5L7 20v-3.5H6a2 2 0 0 1-2-2v-8a2 2 0 0 1 2-2Z"
            }
        }
    }

    pub fn svg_bytes(self) -> &'static [u8] {
        static CACHE: OnceLock<[Vec<u8>; 113]> = OnceLock::new();
        let table = CACHE.get_or_init(|| {
            std::array::from_fn(|idx| build_stroke_svg(Self::ALL[idx].path_data()))
        });
        table[self.index()].as_slice()
    }
}

fn build_stroke_svg(path_data: &str) -> Vec<u8> {
    format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 24 24\" fill=\"none\" stroke=\"#000000\" stroke-width=\"1.75\" stroke-linecap=\"round\" stroke-linejoin=\"round\"><path d=\"{path_data}\"/></svg>"
    )
    .into_bytes()
}

#[derive(IntoElement)]
pub struct Icon {
    name: IconName,
    size_px: f32,
    color: Option<Hsla>,
    rotation_deg: f32,
}

impl Icon {
    pub fn new(name: IconName) -> Self {
        Self {
            name,
            size_px: 16.0,
            color: None,
            rotation_deg: 0.0,
        }
    }

    pub fn size(mut self, size_px: f32) -> Self {
        self.size_px = size_px.clamp(12.0, ICON_MAX_SIZE_PX);
        self
    }

    pub fn rotate(mut self, degrees: f32) -> Self {
        self.rotation_deg = degrees;
        self
    }

    pub fn xs(self) -> Self {
        self.size(12.0)
    }

    pub fn sm(self) -> Self {
        self.size(14.0)
    }

    pub fn md(self) -> Self {
        self.size(16.0)
    }

    pub fn lg(self) -> Self {
        self.size(18.0)
    }

    pub fn xl(self) -> Self {
        self.size(20.0)
    }

    pub fn max(self) -> Self {
        self.size(24.0)
    }

    pub fn color(mut self, color: Hsla) -> Self {
        self.color = Some(color);
        self
    }

    pub fn resolved_size_px(&self) -> f32 {
        self.size_px
    }
}

impl RenderOnce for Icon {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let color = self
            .color
            .unwrap_or_else(|| crate::theme::NoonAppExt::noon(cx).colors.text_1);
        svg()
            .data(self.name.svg_bytes())
            .size(px(self.size_px))
            .flex_shrink_0()
            .text_color(color)
            .with_transformation(Transformation::rotate(radians(
                self.rotation_deg.to_radians(),
            )))
    }
}

#[derive(IntoElement)]
pub struct Logo {
    size_px: f32,
    color: Option<Hsla>,
}

impl Logo {
    pub const ASSET_PATH: &'static str = "noon/logo.svg";

    const SVG: &'static [u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 510.01 512" fill="#000000"><path d="M379.97,288c-3.03,11.74-7.68,22.83-13.7,33.02l91.96,91.95c27.52-35.41,45.95-78.23,51.78-124.97H379.97Z"/><path d="M321.02,366.27c-19.06,11.26-41.28,17.73-65.02,17.73-70.69,0-128-57.31-128-128,0-23.74,6.47-45.96,17.73-65.02L53.77,99.03C20.08,142.38,0,196.84,0,256c0,141.38,114.62,256,256,256,59.16,0,113.62-20.08,156.97-53.77L321.02,366.27Z"/><path d="M190.98,145.73c19.06-11.26,41.28-17.73,65.02-17.73,59.64,0,109.76,40.79,123.97,96h130.04C494.26,97.72,386.55,0,256,0c-59.16,0-113.62,20.08-156.97,53.77L190.98,145.73Z"/></svg>"##;

    pub fn new() -> Self {
        Self {
            size_px: 22.0,
            color: None,
        }
    }

    pub fn size(mut self, size_px: f32) -> Self {
        self.size_px = size_px.clamp(12.0, ICON_MAX_SIZE_PX);
        self
    }

    pub fn color(mut self, color: Hsla) -> Self {
        self.color = Some(color);
        self
    }

    pub const fn svg_bytes() -> &'static [u8] {
        Self::SVG
    }
}

impl Default for Logo {
    fn default() -> Self {
        Self::new()
    }
}

impl RenderOnce for Logo {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let color = self
            .color
            .unwrap_or_else(|| crate::theme::NoonAppExt::noon(cx).colors.text_1);
        svg()
            .data(Self::SVG)
            .size(px(self.size_px))
            .flex_shrink_0()
            .text_color(color)
    }
}

#[derive(IntoElement)]
pub struct PigeonMark {
    size_px: f32,
    color: Option<Hsla>,
}

impl PigeonMark {
    pub const ASSET_PATH: &'static str = "noon/pigeon-mark.svg";

    const SVG: &'static [u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="#000000" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round"><path d="M3 19c4-1 7-4 9-8l6-6 3 1-3 3c0 5-4 10-10 11H3ZM10 11 5 6l7 2"/></svg>"##;

    pub fn new() -> Self {
        Self {
            size_px: 20.0,
            color: None,
        }
    }

    pub fn size(mut self, size_px: f32) -> Self {
        self.size_px = size_px.clamp(12.0, ICON_MAX_SIZE_PX);
        self
    }

    pub fn color(mut self, color: Hsla) -> Self {
        self.color = Some(color);
        self
    }

    pub const fn svg_bytes() -> &'static [u8] {
        Self::SVG
    }
}

impl Default for PigeonMark {
    fn default() -> Self {
        Self::new()
    }
}

impl RenderOnce for PigeonMark {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let color = self
            .color
            .unwrap_or_else(|| crate::theme::NoonAppExt::noon(cx).colors.text_1);
        svg()
            .data(Self::SVG)
            .size(px(self.size_px))
            .flex_shrink_0()
            .text_color(color)
    }
}
