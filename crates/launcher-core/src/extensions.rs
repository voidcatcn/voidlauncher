use std::path::PathBuf;

use crate::error::Result;
use crate::launch::LaunchPlan;
use crate::model::{Checksum, VersionMetadata};
use crate::storage::AccountKind;

/// Compile-time extension hook for transforming official version metadata
/// before installation or launch planning.
pub trait VersionResolver: Send + Sync {
    fn resolver_id(&self) -> &str;
    fn resolve(&self, metadata: VersionMetadata) -> Result<VersionMetadata>;
}

/// Compile-time extension hook for mapping an official artifact URL to
/// alternate sources. Implementations must not receive credentials.
pub trait ArtifactSource: Send + Sync {
    fn source_id(&self) -> &str;
    fn urls(&self, official_url: &str, checksum: &Checksum) -> Vec<String>;
}

/// Registration point for future Microsoft-compatible or third-party account
/// providers. Credentials still belong in `CredentialStore`.
pub trait AuthProvider: Send + Sync {
    fn provider_id(&self) -> &str;
    fn supports(&self, kind: AccountKind) -> bool;
}

/// Compile-time override for locating a Java executable.
pub trait JavaProvider: Send + Sync {
    fn provider_id(&self) -> &str;
    fn resolve(&self, required_major: u32) -> Option<PathBuf>;
}

/// Final mutation hook before a launch plan is passed to the process launcher.
pub trait LaunchHook: Send + Sync {
    fn hook_id(&self) -> &str;
    fn before_spawn(&self, plan: &mut LaunchPlan) -> Result<()>;
}
