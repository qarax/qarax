//! Colours, type and the status tones, in both appearances.

use gpui::{App, Global, Hsla, WindowAppearance, rgb, rgba};
use qarax_api::{hosts::HostStatus, vms::VmStatus};

/// The interface's face: Inter, as static cuts (Regular, Medium, SemiBold),
/// since not every text system applies a variable font's weight axis.
pub const SANS: &str = "Inter";
/// Page titles: Inter's display cut, drawn tighter for large sizes.
pub const DISPLAY: &str = "Inter Display";
/// For what people paste into the CLI: IDs, addresses, image references.
pub const MONO: &str = "Fira Mono";

/// Which appearance the UI uses: the system's, or one chosen in the sidebar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Appearance {
    System,
    Light,
    Dark,
}

impl Appearance {
    pub fn next(self) -> Self {
        match self {
            Appearance::System => Appearance::Light,
            Appearance::Light => Appearance::Dark,
            Appearance::Dark => Appearance::System,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Appearance::System => "Match system",
            Appearance::Light => "Light",
            Appearance::Dark => "Dark",
        }
    }
}

#[derive(Clone, Copy)]
pub struct Colors {
    /// The window behind everything.
    pub base: Hsla,
    /// Panels and rack units, one step above the base.
    pub raised: Hsla,
    /// Wells: bays, meters' tracks.
    pub sunken: Hsla,
    pub hover: Hsla,
    pub line: Hsla,
    pub line_strong: Hsla,
    pub ink: Hsla,
    pub muted: Hsla,
    pub faint: Hsla,
    /// The UID light: what is selected, the primary action, work under way.
    pub accent: Hsla,
    pub accent_soft: Hsla,
    pub on_accent: Hsla,
    pub run: Hsla,
    pub hold: Hsla,
    pub fault: Hsla,
    pub fault_soft: Hsla,
    pub off: Hsla,
    /// Neutral fill of capacity meters.
    pub meter: Hsla,
    pub shadow: Hsla,
}

fn hex(value: u32) -> Hsla {
    rgb(value).into()
}

fn hexa(value: u32) -> Hsla {
    rgba(value).into()
}

impl Colors {
    fn dark() -> Self {
        Self {
            base: hex(0x101318),
            raised: hex(0x171B22),
            sunken: hex(0x0C0F13),
            hover: hex(0x20252E),
            line: hex(0x252B35),
            line_strong: hex(0x333B48),
            ink: hex(0xE8ECF3),
            muted: hex(0x9AA3B2),
            faint: hex(0x687183),
            accent: hex(0x5B95FF),
            accent_soft: hexa(0x5B95FF24),
            on_accent: hex(0x07122B),
            run: hex(0x3DD68C),
            hold: hex(0xF2B544),
            fault: hex(0xFF6369),
            fault_soft: hexa(0xFF636920),
            off: hex(0x5C6575),
            meter: hex(0x8494B3),
            shadow: hexa(0x00000080),
        }
    }

    fn light() -> Self {
        Self {
            base: hex(0xEEF1F5),
            raised: hex(0xFFFFFF),
            sunken: hex(0xE8EBF0),
            hover: hex(0xF0F3F7),
            line: hex(0xDDE2EA),
            line_strong: hex(0xC5CCD8),
            ink: hex(0x151922),
            muted: hex(0x586174),
            faint: hex(0x8A93A5),
            accent: hex(0x1E66F5),
            accent_soft: hexa(0x1E66F51C),
            on_accent: hex(0xFFFFFF),
            run: hex(0x14955A),
            hold: hex(0xB7791F),
            fault: hex(0xD5303A),
            fault_soft: hexa(0xD5303A14),
            off: hex(0xA3ABB9),
            meter: hex(0x6F7E99),
            shadow: hexa(0x1A23331F),
        }
    }

    pub fn tone(&self, tone: Tone) -> Hsla {
        match tone {
            Tone::Run => self.run,
            Tone::Hold => self.hold,
            Tone::Busy => self.accent,
            Tone::Fault => self.fault,
            Tone::Off | Tone::Unknown => self.off,
        }
    }
}

pub struct Theme {
    pub choice: Appearance,
    pub colors: Colors,
}

impl Global for Theme {}

impl Theme {
    pub fn new(choice: Appearance, system: WindowAppearance) -> Self {
        let dark = match choice {
            Appearance::System => {
                matches!(
                    system,
                    WindowAppearance::Dark | WindowAppearance::VibrantDark
                )
            }
            Appearance::Light => false,
            Appearance::Dark => true,
        };
        Self {
            choice,
            colors: if dark {
                Colors::dark()
            } else {
                Colors::light()
            },
        }
    }
}

pub fn colors(cx: &App) -> Colors {
    cx.global::<Theme>().colors
}

/// How a status is drawn: its light's shape and colour. A word always goes
/// with it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Tone {
    /// Up and running: a lit light.
    Run,
    /// Held where it is (paused, suspended, maintenance): pause bars.
    Hold,
    /// Changing, while qarax works on it: a blinking light.
    Busy,
    /// Failed or unreachable: a red square.
    Fault,
    /// Off: an unlit light.
    Off,
    /// qarax can't tell: a dashed ring.
    Unknown,
}

pub fn vm_status(status: &VmStatus) -> (Tone, &'static str) {
    match status {
        VmStatus::Running => (Tone::Run, "Running"),
        VmStatus::Paused => (Tone::Hold, "Paused"),
        VmStatus::Suspended => (Tone::Hold, "Suspended"),
        VmStatus::Interrupted => (Tone::Hold, "Interrupted"),
        VmStatus::Pending => (Tone::Busy, "Pending"),
        VmStatus::Migrating => (Tone::Busy, "Migrating"),
        VmStatus::Committing => (Tone::Busy, "Committing"),
        VmStatus::Created => (Tone::Off, "Created"),
        VmStatus::Shutdown => (Tone::Off, "Shut down"),
        VmStatus::Unknown => (Tone::Unknown, "Unknown"),
    }
}

/// What a VM's status means, for someone new to it.
pub fn vm_status_help(status: &VmStatus) -> &'static str {
    match status {
        VmStatus::Running => "Its guest is up and running.",
        VmStatus::Paused => {
            "Its vCPUs are stopped and its memory is kept. Resume it to carry on where it left off."
        }
        VmStatus::Suspended => {
            "It is saved to its host's disk, memory included, and holds none of the host's memory or CPUs. A call to its guest or a resume wakes it where it left off."
        }
        VmStatus::Interrupted => {
            "It ran until its host stopped it, by rebooting, say. qarax starts it again once the host is up. Stop it to keep it off."
        }
        VmStatus::Created => "It has never been started. Start it to boot it on its host.",
        VmStatus::Shutdown => {
            "Its guest is off. Its disks and settings are kept, so it boots again when you start it."
        }
        VmStatus::Pending => {
            "qarax is preparing its image, starting it or restoring it. Its status changes when that is done."
        }
        VmStatus::Migrating => "It is moving to another host while it keeps running.",
        VmStatus::Committing => {
            "Its disk is being saved as an image. Wait for that to finish before starting it."
        }
        VmStatus::Unknown => "qarax can't tell its state: its host isn't reporting it.",
    }
}

pub fn host_status(status: &HostStatus) -> (Tone, &'static str) {
    match status {
        HostStatus::Up => (Tone::Run, "Up"),
        HostStatus::Down => (Tone::Fault, "Down"),
        HostStatus::Fenced => (Tone::Off, "Fenced"),
        HostStatus::Installing => (Tone::Busy, "Installing"),
        HostStatus::InstallationFailed => (Tone::Fault, "Installation failed"),
        HostStatus::Maintenance => (Tone::Hold, "Maintenance"),
    }
}
