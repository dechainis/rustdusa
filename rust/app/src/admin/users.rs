//! `GET /admin/users`, `/admin/users/:id` and `/admin/users/me` (`api/admin/users`): the user
//! module's users. `me` is the retrieve of the token's actor id, with the same query config and
//! the same `404 User with id: <id> was not found` when that user is gone.

use super::{NotFound, Resource, admin_user, one, only_fields};
use crate::{Shared, store::or_forward};
use axum::{
    body::Body,
    extract::{Request, State},
    response::Response,
};

pub const USERS: Resource = Resource {
    module: "user",
    entity: "User",
    list_key: "users",
    one_key: "user",
    list_config: "admin/users#listTransformQueryConfig",
    one_config: "admin/users#retrieveTransformQueryConfig",
    default_limit: 50,
    not_found: NotFound::Message("User with id: ", " was not found"),
    lower_case_key: false,
    orderable: true,
    finish: None,
    declines_when: None,
};

pub async fn me(State(state): State<Shared>, req: Request<Body>) -> Response {
    let node = only_fields(req.uri().query(), USERS.one_config);
    let answer = match node {
        Some(node) => match admin_user(&state, req.headers()).await {
            Some(user) => one(&state.db, &USERS, user.actor_id, &node).await,
            None => Ok(None),
        },
        None => Ok(None),
    };
    or_forward(&state, req, "user", answer).await
}
