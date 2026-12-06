//! `GET /admin/translations` (`api/admin/translations/route.js`): the translation module's
//! translations, the plain list of [`super::list`] (`limit` 20 by default, ordered by `id`).
//! The route passes cache options to `query.graph`, which only act with the caching feature flag
//! (off by default); its own writes invalidate the tag it uses.
//!
//! `/admin/translations/settings` and `/statistics` are [`super::configuration`], `/entities`
//! is [`super::settings_reads::translation_entities`].

use super::{NotFound, Resource};

pub const TRANSLATIONS: Resource = Resource {
    module: "translation",
    entity: "Translation",
    list_key: "translations",
    one_key: "translation",
    list_config: "admin/translations#listTransformQueryConfig",
    one_config: "admin/translations#retrieveTransformQueryConfig",
    default_limit: 20,
    // There is no retrieve route.
    not_found: NotFound::Empty,
    lower_case_key: false,
    orderable: true,
    finish: None,
    declines_when: None,
};
