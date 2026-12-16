//! Powerfully extensions to the upstream SAG Wiki core.

pub(crate) mod ask;
pub(crate) mod chat_image;
pub(crate) mod figure;
pub(crate) mod file;
pub(crate) mod query;
pub(crate) mod scope;
pub(crate) mod vision;

pub(crate) fn status_with_version(mut status: serde_json::Value) -> serde_json::Value {
    let fields = status.as_object_mut().expect("API status is a JSON object");
    let version = fields["version"].clone();
    fields.shift_insert(1, "sag_version".into(), version);
    status
}
