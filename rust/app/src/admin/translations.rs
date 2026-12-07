//! `GET /admin/translations` (`api/admin/translations/route.js`): the translation module's
//! translations, the plain list of [`super::list`] (`limit` 20 by default, ordered by `id`;
//! `reference_id`, `reference` and `locale_code` filters, [`crate::query_filters`]).
//! The route passes cache options to `query.graph`, which only act with the caching feature flag
//! (off by default); its own writes invalidate the tag it uses.
//!
//! The module's `listTranslations` keeps in each row's `translations` only the active fields of
//! its `reference`, in the settings' order (`filterTranslationFields`). Rows are read here as
//! stored, so the route goes to Medusa while any live translation holds a key that filter would
//! drop, more than one key (whose order would be the settings'), or no object.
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
    declines_when: Some(
        "select exists (select 1 from translation t where t.deleted_at is null and \
         (jsonb_typeof(t.translations) <> 'object' \
          or (select count(*) from jsonb_object_keys(t.translations)) > 1 \
          or exists (select 1 from jsonb_object_keys(t.translations) k where not exists \
             (select 1 from translation_settings s where s.deleted_at is null and s.is_active \
              and s.entity_type = t.reference and jsonb_typeof(s.fields) = 'array' \
              and s.fields ? k))))",
    ),
};
