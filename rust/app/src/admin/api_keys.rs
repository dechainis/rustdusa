//! `GET /admin/api-keys` and `/admin/api-keys/:id` (`api/admin/api-keys`): publishable and
//! secret keys, with their sales channels (a link table) when asked for.
//!
//! The API key module's `listApiKeys` and `listAndCountApiKeys` pass each row through
//! `omitToken` before serializing it: `key.token = key.type === "secret" ? "" : key.token` and
//! `delete key.salt`. So `salt` never shows, and a secret key's `token` (its scrypt hash) is `""`
//! **only when `type` was read too**: with `fields=id,token` the ORM reads no `type`, and Medusa
//! answers the hash. Ported as it is (a quirk listed in docs/routes.md).

use super::{NotFound, Resource};
use serde_json::{Map, Value};

pub const API_KEYS: Resource = Resource {
    module: "api_key",
    entity: "ApiKey",
    list_key: "api_keys",
    one_key: "api_key",
    list_config: "admin/api-keys#listTransformQueryConfig",
    one_config: "admin/api-keys#retrieveTransformQueryConfig",
    default_limit: 20,
    not_found: NotFound::Message("API Key with id: ", " was not found"),
    lower_case_key: false,
    orderable: true,
    finish: Some(omit_token),
    declines_when: None,
};

/// `omitToken`, on a row as the answer writes it: what the request read is what it holds.
fn omit_token(row: &mut Map<String, Value>) {
    row.shift_remove("salt");
    if row.get("type").and_then(Value::as_str) == Some("secret")
        && let Some(token) = row.get_mut("token")
    {
        *token = Value::String(String::new());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn omit_token_as_medusa() {
        let mut row = json!({"id": "a", "token": "h", "salt": "s", "type": "secret"});
        omit_token(row.as_object_mut().unwrap());
        assert_eq!(row, json!({"id": "a", "token": "", "type": "secret"}));
        let mut row = json!({"id": "a", "token": "h"});
        omit_token(row.as_object_mut().unwrap());
        assert_eq!(
            row,
            json!({"id": "a", "token": "h"}),
            "no type read: the hash stays"
        );
        let mut row = json!({"id": "a", "type": "publishable", "token": "pk_1"});
        omit_token(row.as_object_mut().unwrap());
        assert_eq!(row["token"], "pk_1");
    }
}
