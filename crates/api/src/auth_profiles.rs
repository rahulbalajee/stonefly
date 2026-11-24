//! `/api/v1/auth-profiles`: credentials for protected streams. Secrets are write-only: they are
//! accepted on create and update and never returned; responses say which names are set.

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use jiff::Timestamp;
use secrecy::SecretString;
use serde::{Deserialize, Serialize};
use stonefly_application::monitoring::{CreateAuthProfile, UpdateAuthProfile};
use stonefly_application::ports::Page;
use stonefly_domain::monitoring::{
    AllowedHosts, AuthProfile, AuthProfileId, AuthProfileName, Credential, CredentialSummary,
    StaticCredential,
};
use stonefly_domain::{ValidationErrors, Validator};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::auth::{AuthProfilesWrite, Authenticated, Authorized};
use crate::channels::created;
use crate::error::ApiError;
use crate::extract::{ApiJson, ApiPath, ApiQuery};
use crate::fields::{VersionParam, next_cursor, page_request};
use crate::problems::{CreateProblems, DeleteProblems, GetProblems, ListProblems, UpdateProblems};
use crate::state::AppState;

/// A JSON object of names to secret values, kept in the order sent and with every entry,
/// repeats included. Errors name an entry by its position (a rejected name may be a pasted
/// secret), so the positions must be the caller's; a map would sort them and drop repeats.
#[derive(Debug, Default)]
pub(crate) struct NamedSecrets(Vec<(String, SecretString)>);

impl<'de> Deserialize<'de> for NamedSecrets {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Entries;

        impl<'de> serde::de::Visitor<'de> for Entries {
            type Value = NamedSecrets;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("an object of names to string values")
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<Self::Value, A::Error> {
                let mut entries = Vec::with_capacity(map.size_hint().unwrap_or(0).min(64));
                while let Some(entry) = map.next_entry::<String, SecretString>()? {
                    entries.push(entry);
                }
                Ok(NamedSecrets(entries))
            }
        }

        deserializer.deserialize_map(Entries)
    }
}

/// A credential to store. `kind` picks what it adds to each request. Every value is write-only:
/// no response ever contains one.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
#[schema(as = CredentialInput)]
pub(crate) enum CredentialInputDto {
    /// Fixed values sent with every request. At least one is required.
    Static {
        /// Header name to value. Names are case-insensitive; `Host`, `Cookie` and hop-by-hop
        /// headers are refused.
        #[serde(default)]
        #[schema(value_type = BTreeMap<String, String>, write_only)]
        headers: NamedSecrets,
        /// Query parameter name to value, added to every request URL.
        #[serde(default)]
        #[schema(value_type = BTreeMap<String, String>, write_only)]
        query_parameters: NamedSecrets,
        /// Cookie name to value.
        #[serde(default)]
        #[schema(value_type = BTreeMap<String, String>, write_only)]
        cookies: NamedSecrets,
        /// Sent as `Authorization: Bearer <token>`.
        #[serde(default)]
        #[schema(value_type = Option<String>, write_only)]
        bearer_token: Option<SecretString>,
    },
}

impl CredentialInputDto {
    fn into_domain(self) -> Result<Credential, ValidationErrors> {
        match self {
            Self::Static {
                headers,
                query_parameters,
                cookies,
                bearer_token,
            } => StaticCredential::new(headers.0, query_parameters.0, cookies.0, bearer_token)
                .map(Credential::Static),
        }
    }
}

/// What a stored credential sets, without any value.
#[derive(Debug, Serialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[schema(as = CredentialSummary)]
pub(crate) enum CredentialSummaryDto {
    Static {
        /// Lowercase.
        header_names: Vec<String>,
        query_parameter_names: Vec<String>,
        cookie_names: Vec<String>,
        bearer_token_set: bool,
    },
}

impl From<&CredentialSummary> for CredentialSummaryDto {
    fn from(summary: &CredentialSummary) -> Self {
        match summary {
            CredentialSummary::Static {
                header_names,
                query_parameter_names,
                cookie_names,
                bearer_token_set,
            } => Self::Static {
                header_names: header_names.clone(),
                query_parameter_names: query_parameter_names.clone(),
                cookie_names: cookie_names.clone(),
                bearer_token_set: *bearer_token_set,
            },
        }
    }
}

/// A named credential that endpoints refer to, shown without its secret values.
#[derive(Debug, Serialize, ToSchema)]
#[schema(as = AuthProfile)]
pub(crate) struct AuthProfileResponse {
    id: Uuid,
    name: String,
    /// The hosts the credential may be sent to: exact host names, or `*.` and a domain for
    /// every host below it. Not secret.
    allowed_hosts: Vec<String>,
    credential: CredentialSummaryDto,
    /// Send it back with an update or delete; it moves on every change.
    version: i64,
    /// RFC 3339, UTC.
    #[schema(value_type = String, format = DateTime)]
    created_at: Timestamp,
    /// RFC 3339, UTC.
    #[schema(value_type = String, format = DateTime)]
    updated_at: Timestamp,
}

impl From<AuthProfile> for AuthProfileResponse {
    fn from(profile: AuthProfile) -> Self {
        Self {
            id: profile.id().as_uuid(),
            name: profile.name().as_str().to_owned(),
            allowed_hosts: profile.allowed_hosts().to_strings(),
            credential: profile.summary().into(),
            version: profile.version(),
            created_at: profile.created_at(),
            updated_at: profile.updated_at(),
        }
    }
}

/// One page of auth profiles, oldest first.
#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct AuthProfilePage {
    items: Vec<AuthProfileResponse>,
    /// Pass as `cursor` for the next page; null on the last page.
    next_cursor: Option<String>,
}

impl From<Page<AuthProfile>> for AuthProfilePage {
    fn from(page: Page<AuthProfile>) -> Self {
        Self {
            next_cursor: next_cursor(&page),
            items: page
                .items
                .into_iter()
                .map(AuthProfileResponse::from)
                .collect(),
        }
    }
}

#[derive(Debug, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub(crate) struct AuthProfileListParams {
    /// Page size, 1 to 200. Default 50.
    limit: Option<u32>,
    /// The `next_cursor` of the previous page.
    cursor: Option<String>,
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
#[schema(as = CreateAuthProfile)]
pub(crate) struct CreateAuthProfileRequest {
    /// 1 to 100 characters, unique in the tenant ignoring case.
    name: String,
    /// The hosts the credential may be sent to, 1 to 50: exact host names (`cdn.example.com`)
    /// or `*.` and a domain of at least two labels for every host below it
    /// (`*.example.com`). An endpoint can use the profile only with a URL on one of them.
    allowed_hosts: Vec<String>,
    credential: CredentialInputDto,
}

impl CreateAuthProfileRequest {
    fn into_command(self) -> Result<CreateAuthProfile, ValidationErrors> {
        let mut v = Validator::default();
        let name = v.check(AuthProfileName::parse(&self.name));
        let allowed_hosts = v.check_all(AllowedHosts::parse(&self.allowed_hosts));
        let credential = v.check_all(self.credential.into_domain());
        v.finish(|| {
            Some(CreateAuthProfile {
                name: name?,
                allowed_hosts: allowed_hosts?,
                credential: credential?,
            })
        })
    }
}

/// The fields to change; a field left out stays as it is. Leaving out `credential` keeps the
/// stored secret; sending one replaces all of it.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
#[schema(as = UpdateAuthProfile)]
pub(crate) struct UpdateAuthProfileRequest {
    /// The version you read.
    version: i64,
    name: Option<String>,
    /// Replaces the list. Refused with 409 while an endpoint using the profile has a URL host
    /// the new list leaves out.
    allowed_hosts: Option<Vec<String>>,
    credential: Option<CredentialInputDto>,
}

impl UpdateAuthProfileRequest {
    fn into_command(self) -> Result<UpdateAuthProfile, ValidationErrors> {
        let mut v = Validator::default();
        let name = self.name.map(|raw| v.check(AuthProfileName::parse(&raw)));
        let allowed_hosts = self
            .allowed_hosts
            .map(|raw| v.check_all(AllowedHosts::parse(&raw)));
        let credential = self.credential.map(|raw| v.check_all(raw.into_domain()));
        let version = self.version;
        v.finish(|| {
            Some(UpdateAuthProfile {
                version,
                name: match name {
                    Some(name) => Some(name?),
                    None => None,
                },
                allowed_hosts: match allowed_hosts {
                    Some(hosts) => Some(hosts?),
                    None => None,
                },
                credential: match credential {
                    Some(credential) => Some(credential?),
                    None => None,
                },
            })
        })
    }
}

/// List auth profiles, oldest first.
#[utoipa::path(
    get,
    path = "/auth-profiles",
    tag = "auth_profiles",
    operation_id = "listAuthProfiles",
    params(AuthProfileListParams),
    responses((status = 200, description = "One page of auth profiles", body = AuthProfilePage), ListProblems)
)]
pub(crate) async fn list_auth_profiles(
    State(state): State<AppState>,
    Authenticated(actor): Authenticated,
    ApiQuery(params): ApiQuery<AuthProfileListParams>,
) -> Result<Json<AuthProfilePage>, ApiError> {
    let mut v = Validator::default();
    let page = page_request(&mut v, params.limit, params.cursor.as_deref());
    let page = v.finish(|| page)?;
    let page = state.auth_profiles.list(&actor, page).await?;
    Ok(Json(page.into()))
}

/// Store a credential. Its values are encrypted at rest and never returned.
#[utoipa::path(
    post,
    path = "/auth-profiles",
    tag = "auth_profiles",
    operation_id = "createAuthProfile",
    request_body = CreateAuthProfileRequest,
    responses(
        (status = 201, description = "Created; `Location` names it", body = AuthProfileResponse,
            headers(("Location" = String, description = "The auth profile's URL"))),
        CreateProblems
    )
)]
pub(crate) async fn create_auth_profile(
    State(state): State<AppState>,
    Authorized(actor, _): Authorized<AuthProfilesWrite>,
    ApiJson(body): ApiJson<CreateAuthProfileRequest>,
) -> Result<Response, ApiError> {
    let profile = state
        .auth_profiles
        .create(&actor, body.into_command()?)
        .await?;
    let location = format!("/api/v1/auth-profiles/{}", profile.id());
    Ok(created(&location, AuthProfileResponse::from(profile)))
}

/// One auth profile, without its secret values.
#[utoipa::path(
    get,
    path = "/auth-profiles/{id}",
    tag = "auth_profiles",
    operation_id = "getAuthProfile",
    params(("id" = Uuid, Path, description = "Auth profile id")),
    responses((status = 200, description = "The auth profile", body = AuthProfileResponse), GetProblems)
)]
pub(crate) async fn get_auth_profile(
    State(state): State<AppState>,
    Authenticated(actor): Authenticated,
    ApiPath(id): ApiPath<Uuid>,
) -> Result<Json<AuthProfileResponse>, ApiError> {
    let profile = state
        .auth_profiles
        .get(&actor, AuthProfileId::from_uuid(id))
        .await?;
    Ok(Json(profile.into()))
}

/// Change an auth profile's name, allowed hosts or credential. Send the version you read.
#[utoipa::path(
    patch,
    path = "/auth-profiles/{id}",
    tag = "auth_profiles",
    operation_id = "updateAuthProfile",
    params(("id" = Uuid, Path, description = "Auth profile id")),
    request_body = UpdateAuthProfileRequest,
    responses((status = 200, description = "The auth profile as stored", body = AuthProfileResponse), UpdateProblems)
)]
pub(crate) async fn update_auth_profile(
    State(state): State<AppState>,
    Authorized(actor, _): Authorized<AuthProfilesWrite>,
    ApiPath(id): ApiPath<Uuid>,
    ApiJson(body): ApiJson<UpdateAuthProfileRequest>,
) -> Result<Json<AuthProfileResponse>, ApiError> {
    let profile = state
        .auth_profiles
        .update(&actor, AuthProfileId::from_uuid(id), body.into_command()?)
        .await?;
    Ok(Json(profile.into()))
}

/// Delete an auth profile and erase its secret. Refused while an endpoint uses it.
#[utoipa::path(
    delete,
    path = "/auth-profiles/{id}",
    tag = "auth_profiles",
    operation_id = "deleteAuthProfile",
    params(("id" = Uuid, Path, description = "Auth profile id"), VersionParam),
    responses((status = 204, description = "Deleted"), DeleteProblems)
)]
pub(crate) async fn delete_auth_profile(
    State(state): State<AppState>,
    Authorized(actor, _): Authorized<AuthProfilesWrite>,
    ApiPath(id): ApiPath<Uuid>,
    ApiQuery(params): ApiQuery<VersionParam>,
) -> Result<StatusCode, ApiError> {
    state
        .auth_profiles
        .delete(&actor, AuthProfileId::from_uuid(id), params.version)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}
