use std::fmt;

use clap::ValueEnum;

/// Verification privilege and speed tiers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum Tier {
    /// Seconds, zero database, zero /dev/kvm.
    Fast,
    /// Ephemeral PostgreSQL + migrations + sqlx metadata + DB/HTTP tests, zero /dev/kvm.
    Integration,
    /// Real Compose/VMM E2E suite (requires /dev/kvm), then a check for leftover Compose resources.
    Kvm,
}

impl fmt::Display for Tier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Fast => f.write_str("fast"),
            Self::Integration => f.write_str("integration"),
            Self::Kvm => f.write_str("kvm"),
        }
    }
}

/// Individual verification checks selectable via `--only` / `--skip` and `--changed`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, ValueEnum)]
pub enum Check {
    Conventions,
    Fmt,
    Clippy,
    Openapi,
    Unit,
    E2eLint,
    Shell,
    Audit,
    Webui,
    DbTests,
    Sqlx,
    E2e,
    Hygiene,
}

impl Check {
    pub fn tier(self) -> Tier {
        match self {
            Self::Conventions
            | Self::Fmt
            | Self::Clippy
            | Self::Openapi
            | Self::Unit
            | Self::E2eLint
            | Self::Shell
            | Self::Audit
            | Self::Webui => Tier::Fast,
            Self::DbTests | Self::Sqlx => Tier::Integration,
            Self::E2e | Self::Hygiene => Tier::Kvm,
        }
    }

    pub fn slug(self) -> &'static str {
        match self {
            Self::Conventions => "conventions",
            Self::Fmt => "fmt",
            Self::Clippy => "clippy",
            Self::Openapi => "openapi",
            Self::Unit => "unit",
            Self::E2eLint => "e2e-lint",
            Self::Shell => "shell",
            Self::Audit => "audit",
            Self::Webui => "webui",
            Self::DbTests => "db-tests",
            Self::Sqlx => "sqlx",
            Self::E2e => "e2e",
            Self::Hygiene => "hygiene",
        }
    }

    /// Canonical execution order for each tier.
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
                Self::Webui,
            ],
            Tier::Integration => &[Self::DbTests, Self::Sqlx],
            Tier::Kvm => &[Self::E2e, Self::Hygiene],
        }
    }
}

impl fmt::Display for Check {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.slug())
    }
}
