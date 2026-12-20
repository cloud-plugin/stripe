pub mod billing;
pub mod checkout;
pub mod inbox;
pub mod webhook;

use serde::Deserialize;

#[derive(
    schemars::JsonSchema, Clone, Copy, Debug, Deserialize, serde::Serialize, Eq, PartialEq,
)]
#[serde(rename_all = "snake_case")]
pub enum Environment {
    Test,
    Live,
}

impl Environment {
    pub fn livemode(self) -> bool {
        matches!(self, Self::Live)
    }
}

pub fn valid_account_id(value: &str) -> bool {
    stripe_id(value, "acct_")
}

fn stripe_id(value: &str, prefix: &str) -> bool {
    value.len() <= 255
        && value.strip_prefix(prefix).is_some_and(|suffix| {
            !suffix.is_empty()
                && suffix
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        })
}
pub mod payments;
pub mod transports;
