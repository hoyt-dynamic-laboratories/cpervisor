//! Shared managed-web limits used by runtime behavior and canonical tool descriptions.
pub(crate) const WEB_CONNECT_TIMEOUT_SECONDS: u64 = 10;
pub(crate) const WEB_OPERATION_TIMEOUT_SECONDS: u64 = 30;
pub(crate) const WEB_MAX_REDIRECTS: usize = 5;
pub(crate) const WEB_MAX_BODY_BYTES: usize = 2 * 1024 * 1024;
pub(crate) const WEB_MAX_RETURN_BYTES: usize = 64 * 1024;
