use serde::{Deserialize, Serialize};

pub const DEFAULT_OMP_VERSION: &str = "19.9.0";
pub const DEFAULT_HAX_VERSION: &str = "0.8.0";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Harness {
    #[default]
    Omp,
    Hax,
}

impl Harness {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Omp => "omp",
            Self::Hax => "hax",
        }
    }

    pub const fn default_version(self) -> &'static str {
        match self {
            Self::Omp => DEFAULT_OMP_VERSION,
            Self::Hax => DEFAULT_HAX_VERSION,
        }
    }
}
