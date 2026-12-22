use std::fmt;

use clap::ValueEnum;

/// Verification tiers, by what they need from the machine.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum Tier {
    /// No database, no /dev/kvm.
    Fast,
    /// A throwaway Postgres container, no /dev/kvm.
    Integration,
    /// The Compose/VMM E2E suite (requires /dev/kvm).
    Kvm,
    /// The desktop app in `ui/` (requires the host's display libraries and a
    /// Vulkan driver).
    Ui,
}

/// Individual checks, selectable with `--only` / `--skip`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum Check {
    Conventions,
    Fmt,
    Clippy,
    Openapi,
    Unit,
    E2eLint,
    Shell,
    Audit,
    DbTests,
    Sqlx,
    E2e,
    UiFmt,
    UiClippy,
    UiTest,
    UiSnapshot,
}

impl Check {
    /// Each tier's checks, in the order they run.
    ///
    /// Within `Integration`, `DbTests` runs before `Sqlx` because `cargo sqlx prepare`
    /// rebuilds query crates without `SQLX_OFFLINE=true`.
    pub fn for_tier(tier: Tier) -> &'static [Self] {
        match tier {
            Tier::Fast => &[
                Self::Conventions,
                Self::Fmt,
                Self::Clippy,
                Self::Openapi,
                Self::Unit,
                Self::E2eLint,
                Self::Shell,
                Self::Audit,
            ],
            Tier::Integration => &[Self::DbTests, Self::Sqlx],
            Tier::Kvm => &[Self::E2e],
            Tier::Ui => &[Self::UiFmt, Self::UiClippy, Self::UiTest, Self::UiSnapshot],
        }
    }
}

/// Prints the name the command line takes (`e2e-lint`, `db-tests`).
fn write_cli_name(value: &impl ValueEnum, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    let name = value
        .to_possible_value()
        .expect("no variant is #[value(skip)]");
    f.pad(name.get_name())
}

impl fmt::Display for Tier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write_cli_name(self, f)
    }
}

impl fmt::Display for Check {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write_cli_name(self, f)
    }
}
