//! Interactive provider sign-in types.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

#[derive(Debug, Clone, Default, Serialize, Deserialize, TS, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SignInMethod {
    #[default]
    Browser,
    DeviceCode,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct StartProviderSignInRequest {
    #[serde(default)]
    #[ts(optional, as = "Option<_>")]
    pub method: SignInMethod,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[serde(tag = "method", rename_all = "snake_case")]
#[ts(optional_fields = nullable)]
pub enum StartProviderSignInResponse {
    Browser {
        auth_url: String,
        login_id: String,
    },
    DeviceCode {
        verification_url: String,
        user_code: String,
        login_id: String,
    },
}

/// Where a provider's sign-in stands. `not_on_plan` is a program signed in
/// with something other than the person's plan, such as an API key, which is
/// given no turn until the person says it may work on that.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ProviderSignInStatus {
    SignedOut,
    SigningIn,
    SignedIn,
    NotOnPlan,
    Expired,
}

/// What the account a provider's turns run on is billed as. `account` is one
/// the person is signed in with where the program does not say whether it has
/// a plan or is billed by what it uses. `own_setup` is whatever an installed
/// program is set up with beside a plan, such as a gateway or a key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ProviderAccountKind {
    Subscription,
    Account,
    ApiKey,
    AmazonBedrock,
    GoogleCloud,
    OwnSetup,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct ProviderAccount {
    pub kind: ProviderAccountKind,
    pub email: Option<String>,
    pub plan: Option<String>,
    /// The program's own name for what it works on, such as a workspace or
    /// where a key came from.
    pub named: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct ProviderSignInState {
    pub status: ProviderSignInStatus,
    pub account: Option<ProviderAccount>,
}
