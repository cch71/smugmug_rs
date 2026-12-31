/*
 * Copyright (c) 2025 Craig Hamilton and Contributors.
 * Licensed under either of
 *  - Apache License, Version 2.0 <http://www.apache.org/licenses/LICENSE-2.0> OR
 *  - MIT license <http://opensource.org/licenses/MIT>
 *  at your option.
 */
use crate::v2::errors::SmugMugError;
use crate::v2::oauth::oauth1_authorization_header;
use crate::v2::upload::{UploadedImage, parse_upload_response};
use bytes::Bytes;
use jiff::{SignedDuration, Timestamp};
use num_enum::TryFromPrimitive;
use reqwest::Response as ReqwestResponse;
use reqwest::header::HeaderMap;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use std::sync::{Arc, RwLock};

// Root SmugMug API
pub(crate) const API_ORIGIN: &str = "https://api.smugmug.com";
pub(crate) const UPLOAD_ORIGIN: &str = "https://upload.smugmug.com";

pub(crate) fn retry_after_header(headers: &HeaderMap) -> Option<u64> {
    headers
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse().ok())
}

// Builds a full API url from a uri (which may already carry a query, such as a `Pages.NextPage`
// uri) and adds any of the given params whose key isn't already in the query.  If a key is
// given more than once, the first value is used.
//
// SmugMug's `NextPage` keeps `start`/`count` but drops other params such as `_verbosity`,
// `_expandmethod` and sometimes `_expand`, so paging has to put them back.
pub(crate) fn api_url_with_params(
    uri: &str,
    params: &ApiParams<'_>,
) -> Result<url::Url, SmugMugError> {
    let mut req_url = url::Url::parse(API_ORIGIN)?.join(uri)?;
    let mut existing: Vec<String> = req_url.query_pairs().map(|(k, _)| k.into_owned()).collect();
    let mut missing = Vec::new();
    for (k, v) in params {
        if !existing.iter().any(|e| e == k) {
            existing.push(k.to_string());
            missing.push((k, v));
        }
    }
    if !missing.is_empty() {
        req_url.query_pairs_mut().extend_pairs(missing);
    }
    Ok(req_url)
}

/// Handles the lower level communication with the SmugMug REST API.
#[derive(Default, Clone)]
pub struct Client {
    inner: Arc<ClientRef>,
}

impl Client {
    /// Creates a new SmugMug client instance from the provided credentials
    pub fn new(creds: Creds) -> Self {
        Self {
            inner: Arc::new(ClientRef::new(creds)),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_test_origins(creds: Creds, api: &str, upload: &str) -> Self {
        Self {
            inner: Arc::new(ClientRef::with_origins(creds, api, upload)),
        }
    }

    /// Performs a GET request to the SmugMug API
    pub async fn get<T: DeserializeOwned>(
        &self,
        url: &str,
        params: Option<&ApiParams<'_>>,
    ) -> Result<Response<T>, SmugMugError> {
        self.inner.get::<T>(url, params).await
    }

    /// Performs a GET request for binary data to the SmugMug API
    pub async fn get_binary_data(
        &self,
        url: &str,
        params: Option<&ApiParams<'_>>,
    ) -> Result<Response<Bytes>, SmugMugError> {
        self.inner.get_binary_data(url, params).await
    }

    /// Performs a PATCH request to the SmugMug API
    pub async fn patch<T: DeserializeOwned>(
        &self,
        url: &str,
        data: Vec<u8>,
        params: Option<&ApiParams<'_>>,
    ) -> Result<Response<T>, SmugMugError> {
        self.inner.patch::<T>(url, data, params).await
    }

    /// Performs a POST request to the SmugMug API
    pub async fn post<T: DeserializeOwned>(
        &self,
        url: &str,
        data: Vec<u8>,
        params: Option<&ApiParams<'_>>,
    ) -> Result<Response<T>, SmugMugError> {
        self.inner.post::<T>(url, data, params).await
    }

    pub(crate) async fn send_upload_request(
        &self,
        headers: HeaderMap,
        body: reqwest::Body,
    ) -> Result<UploadedImage, SmugMugError> {
        self.inner.send_upload_request(headers, body).await
    }

    /// Retrieves the last update for the API rate limit information.  This will return none if
    /// a get/post/patch API call hasn't been made yet.
    ///
    /// *NOTE: This isn't updated after [`Self::get_binary_data`] calls used in retrieving images/videos*
    pub fn get_last_rate_limit_window_update(&self) -> Option<Arc<RateLimitWindow>> {
        let rate_window = self
            .inner
            .last_rate_window
            .read()
            .expect("Failed read locking for last rate window update")
            .clone();
        if rate_window.is_valid() {
            Some(rate_window)
        } else {
            None
        }
    }
}

// Internal representation of the client
struct ClientRef {
    creds: Creds,
    https_client: reqwest::Client,
    api_origin_url: url::Url,
    upload_origin_url: url::Url,
    last_rate_window: RwLock<Arc<RateLimitWindow>>,
}

impl Default for ClientRef {
    fn default() -> Self {
        Self::new(Creds::default())
    }
}

impl ClientRef {
    // Creates a new SmugMug client instance from the provided credentials
    fn new(creds: Creds) -> Self {
        Self::with_origins(creds, API_ORIGIN, UPLOAD_ORIGIN)
    }

    fn with_origins(creds: Creds, api: &str, upload: &str) -> Self {
        Self {
            creds,
            https_client: reqwest::Client::new(),
            api_origin_url: url::Url::parse(api).expect("valid API origin"),
            upload_origin_url: url::Url::parse(upload).expect("valid upload origin"),
            last_rate_window: RwLock::new(Arc::new(RateLimitWindow::default())),
        }
    }

    fn ensure_write_origin(&self, url: &url::Url, kind: &str) -> Result<(), SmugMugError> {
        if url.origin() != self.api_origin_url.origin() {
            return Err(SmugMugError::InvalidInput(format!(
                "{kind} URL origin does not match configured API origin"
            )));
        }
        Ok(())
    }

    // Performs a GET request to the SmugMug API
    async fn get<T: DeserializeOwned>(
        &self,
        url: &str,
        params: Option<&ApiParams<'_>>,
    ) -> Result<Response<T>, SmugMugError> {
        let req_url = self.create_req(url, params)?;

        // If we are in read-only mode we have to do this a little different.  Since other functions
        // require Oauth1 singing, this is only needed for get.
        let resp = if self.creds.are_all_tokens_available() {
            let auth_header = self.creds.create_oauth1_header("GET", &req_url)?;
            self.https_client
                .clone()
                .get(req_url)
                .header("Accept", "application/json")
                .header("Authorization", auth_header)
                .send()
                .await?
        } else {
            self.https_client
                .clone()
                .get(req_url)
                .header("Accept", "application/json")
                .send()
                .await?
        };
        self.handle_json_response(resp).await
    }

    // Performs a GET request for binary data to the SmugMug API
    async fn get_binary_data(
        &self,
        url: &str,
        params: Option<&ApiParams<'_>>,
    ) -> Result<Response<Bytes>, SmugMugError> {
        let req_url = self.create_req(url, params)?;

        // If we are in read-only mode we have to do this a little different.  Since other functions
        // require Oauth1 singing, this is only needed for get.
        let resp = if self.creds.are_all_tokens_available() {
            let auth_header = self.creds.create_oauth1_header("GET", &req_url)?;
            self.https_client
                .clone()
                .get(req_url)
                .header("Authorization", auth_header)
                .send()
                .await?
        } else {
            self.https_client.clone().get(req_url).send().await?
        };

        // Rate Limits aren't returned for this kind of call

        // Check if the http error code returned was an error
        self.error_on_http_status(&resp, None)?;

        // Pull out the payload
        match resp.bytes().await {
            Ok(body) => Ok(Response {
                payload: Some(body),
                rate_limit: None,
            }),
            Err(err) => Err(err.into()),
        }
    }

    // Performs a PATCH request to the SmugMug API
    async fn patch<T: DeserializeOwned>(
        &self,
        url: &str,
        data: Vec<u8>,
        params: Option<&ApiParams<'_>>,
    ) -> Result<Response<T>, SmugMugError> {
        let req_url = self.create_req(url, params)?;
        self.ensure_write_origin(&req_url, "PATCH")?;
        let auth_header = self.creds.create_oauth1_header("PATCH", &req_url)?;
        let resp = self
            .https_client
            .clone()
            .patch(req_url)
            .header("Accept", "application/json")
            .header("Content-Type", "application/json")
            .header("Authorization", auth_header)
            .body(data)
            .send()
            .await?;
        self.handle_json_response(resp).await
    }

    // Performs a POST request to the SmugMug API
    async fn post<T: DeserializeOwned>(
        &self,
        url: &str,
        data: Vec<u8>,
        params: Option<&ApiParams<'_>>,
    ) -> Result<Response<T>, SmugMugError> {
        let req_url = self.create_req(url, params)?;
        self.ensure_write_origin(&req_url, "POST")?;
        let auth_header = self.creds.create_oauth1_header("POST", &req_url)?;
        let resp = self
            .https_client
            .clone()
            .post(req_url)
            .header("Accept", "application/json")
            .header("Content-Type", "application/json")
            .header("Authorization", auth_header)
            .body(data)
            .send()
            .await?;
        self.handle_json_response(resp).await
    }

    async fn send_upload_request(
        &self,
        headers: HeaderMap,
        body: reqwest::Body,
    ) -> Result<UploadedImage, SmugMugError> {
        let upload_url = self.upload_origin_url.join("/")?;
        let auth_header = self.creds.create_oauth1_header("POST", &upload_url)?;
        let resp = self
            .https_client
            .post(upload_url)
            .headers(headers)
            .header("Authorization", auth_header)
            .body(body)
            .send()
            .await?;
        let status = resp.status();
        let resp_headers = resp.headers().clone();
        let resp_body = resp
            .bytes()
            .await
            .map_err(|err| SmugMugError::Uncertain(format!("reading upload response: {err}")))?;
        parse_upload_response(status, &resp_headers, &resp_body)
    }

    // Parse the rate limit headers that are returned.
    fn extract_rate_limits_from_response(&self, resp: &ReqwestResponse) -> Arc<RateLimitWindow> {
        // Extract the rate limits
        let rate_limit = Arc::new(RateLimitWindow::from_reqwest_headers(
            Timestamp::now(),
            resp.headers(),
        ));

        // Write the latest value to the clients stores last rate window update area
        self.last_rate_window
            .write()
            .map(|mut v| {
                *v = rate_limit.clone();
            })
            .unwrap();
        rate_limit
    }

    // Returns an error on an http error
    fn error_on_http_status(
        &self,
        resp: &ReqwestResponse,
        rate_limit: Option<&RateLimitWindow>,
    ) -> Result<(), SmugMugError> {
        let retry_after = rate_limit
            .and_then(|v| v.retry_after_seconds())
            .or_else(|| retry_after_header(resp.headers()));
        let status = resp.status().as_u16();
        let _ = resp.error_for_status_ref().map_err(|v| match status {
            429 => match retry_after {
                Some(secs) => SmugMugError::ApiResponseTooManyRequests(secs),
                None => SmugMugError::from(v),
            },
            503 => SmugMugError::ServiceUnavailable { retry_after },
            _ => SmugMugError::from(v),
        })?;
        Ok(())
    }

    // Response handling logic
    async fn handle_json_response<T: DeserializeOwned>(
        &self,
        resp: ReqwestResponse,
    ) -> Result<Response<T>, SmugMugError> {
        // Get current rate limit values
        let rate_limit = self.extract_rate_limits_from_response(&resp);

        // Check if the http error code returned was an error
        self.error_on_http_status(&resp, Some(&rate_limit))?;

        // get the payload bytes
        let payload_bytes = resp.bytes().await?;

        if log::log_enabled!(log::Level::Debug)
            && let Ok(val) = serde_json::from_slice::<serde_json::Value>(&payload_bytes)
        {
            log::debug!("JSON Raw Resp: {}", serde_json::to_string_pretty(&val)?);
        }

        // Pull out the payload
        match serde_json::from_slice::<ResponseBody<T>>(payload_bytes.as_ref()) {
            Ok(body) => {
                if !body.is_success() {
                    return Err(SmugMugError::ApiResponse(body.code, body.message));
                }
                Ok(Response {
                    payload: body.response,
                    rate_limit: Some(rate_limit),
                })
            }
            Err(err) => {
                if log::log_enabled!(log::Level::Debug) {
                    log::debug!(
                        "Payload parse error: {}",
                        String::from_utf8(payload_bytes.to_vec()).unwrap()
                    );
                }
                Err(SmugMugError::ApiResponseMalformed(err))
            }
        }
    }

    // Creates the request with the given params
    fn create_req(
        &self,
        url: &str,
        params: Option<&ApiParams<'_>>,
    ) -> Result<reqwest::Url, SmugMugError> {
        let mut req_url = params.map_or(reqwest::Url::parse(url), |v| {
            reqwest::Url::parse_with_params(url, v)
        })?;

        if self.creds.access_token.is_none() || self.creds.token_secret.is_none() {
            req_url = reqwest::Url::parse_with_params(
                req_url.as_str(),
                [("APIKey", &self.creds.consumer_api_key)],
            )?;
        }
        if log::log_enabled!(log::Level::Trace) {
            log::trace!("Outgoing request url: {}", req_url.as_str());
        }
        Ok(req_url)
    }
}

impl std::fmt::Debug for Client {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ApiClient").finish()
    }
}

/// This can be filter types as well as other parameters the specific API expects
pub type ApiParams<'a> = [(&'a str, &'a str)];

/// API Error codes per the SmugMug API site
#[derive(Debug, TryFromPrimitive)]
#[repr(u32)]
pub enum ApiErrorCodes {
    // Successful Codes
    Ok = 200,
    CreatedSuccessfully = 201,
    Accepted = 202,
    MovedPermanently = 301,
    MovedTemporarily = 302,

    // Failing Codes
    BadRequest = 400,
    Unauthorized = 401,
    PaymentRequired = 402,
    Forbidden = 403,
    NotFound = 404,
    MethodNotAllowed = 405,
    BadAccept = 406,
    Conflict = 409,
    TooManyRequests = 429,
    InternalServerError = 500,
    ServiceUnavailable = 503,
}

/// The call rate limits returned from the REST API call.
#[derive(Default, Clone)]
pub struct RateLimitWindow {
    num_remaining_requests: Option<u64>,
    current_window_reset_datetime: Option<Timestamp>,
    retry_after_seconds: Option<u64>,
    timestamp: Timestamp,
}

impl RateLimitWindow {
    // Pull out the rate limit headers
    fn from_reqwest_headers(timestamp: Timestamp, headers: &HeaderMap) -> Self {
        // Parse the headers fully per call since we are rate limited and taking time to parse
        // is potentially better than storing raw and performance of parsing on call.
        let retry_after_seconds = retry_after_header(headers);

        let num_remaining_requests = headers
            .get("x-ratelimit-remaining")
            .and_then(|v| v.to_str().map_or(None, |v| v.parse().ok()));

        let current_window_reset_datetime = headers.get("x-ratelimit-reset").and_then(|v| {
            v.to_str().map_or(None, |v| {
                v.parse::<i64>()
                    .ok()
                    .and_then(|v| Timestamp::from_second(v).ok())
            })
        });

        RateLimitWindow {
            num_remaining_requests,
            current_window_reset_datetime,
            retry_after_seconds,
            timestamp,
        }
    }

    /// Number of remaining requests until a [`SmugMugError::ApiResponseTooManyRequests`] error
    pub fn num_remaining_requests(&self) -> Option<u64> {
        self.num_remaining_requests
    }

    /// UTC Date/Time until current rate window ends
    pub fn window_reset_datetime(&self) -> Option<Timestamp> {
        self.current_window_reset_datetime
    }

    /// If the [`SmugMugError::ApiResponseTooManyRequests`] error is returned this will be the
    /// number of seconds until API calls can be resumed
    pub fn retry_after_seconds(&self) -> Option<u64> {
        self.retry_after_seconds
    }

    /// Returns true if either [`Self::num_remaining_requests`] or [`Self::retry_after_seconds`] are not None
    pub fn is_valid(&self) -> bool {
        self.num_remaining_requests.is_some() || self.retry_after_seconds.is_some()
    }

    /// If the caller has used up the number of request allocated, then the time returned indicates
    /// when requests can be resumed
    pub fn resume_after(&self) -> Option<Timestamp> {
        self.retry_after_seconds
            .and_then(|v| i64::try_from(v).ok())
            .and_then(|v| {
                self.timestamp
                    .checked_add(SignedDuration::from_secs(v))
                    .ok()
            })
    }

    /// Timestamp this was recorded
    pub fn timestamp(&self) -> Timestamp {
        self.timestamp
    }
}

/// Response returned by the [`Client`]` get/get_binary_data/post/patch/requests
pub struct Response<T> {
    /// Request data being returned.
    pub payload: Option<T>,
    /// Returns rate limit for the last call.  This will be None for binary data retrieval.
    pub rate_limit: Option<Arc<RateLimitWindow>>,
}

/// Holds credentials used for accessing/signing REST requests
#[derive(Default, Clone)]
pub struct Creds {
    consumer_api_key: String,
    consumer_api_secret: Option<String>,
    access_token: Option<String>,
    token_secret: Option<String>,
}

impl Creds {
    /// Creates credentials from the tokens
    /// Only the consumer_api_key is required for working with public SmugMug Accounts
    pub fn from_tokens(
        consumer_api_key: &str,
        consumer_api_secret: Option<&str>,
        access_token: Option<&str>,
        token_secret: Option<&str>,
    ) -> Self {
        Self {
            consumer_api_key: consumer_api_key.into(),
            consumer_api_secret: consumer_api_secret.map(|v| v.into()),
            access_token: access_token.map(|v| v.into()),
            token_secret: token_secret.map(|v| v.into()),
        }
    }

    fn are_all_tokens_available(&self) -> bool {
        !self.consumer_api_key.is_empty()
            && self.consumer_api_secret.is_some()
            && self.access_token.is_some()
            && self.token_secret.is_some()
    }

    fn create_oauth1_header(
        &self,
        method: &str,
        url: &reqwest::Url,
    ) -> Result<String, SmugMugError> {
        let access_token = self
            .access_token
            .as_ref()
            .ok_or(SmugMugError::Auth("Access token not found".to_string()))?;
        let consumer_api_secret = self
            .consumer_api_secret
            .as_ref()
            .ok_or(SmugMugError::Auth("Consumer secret not found".to_string()))?;
        let token_secret = self
            .token_secret
            .as_ref()
            .ok_or(SmugMugError::Auth("Token secret not found".to_string()))?;

        Ok(oauth1_authorization_header(
            method,
            url,
            &self.consumer_api_key,
            consumer_api_secret,
            Some((access_token, token_secret)),
        ))
    }
}

impl std::fmt::Debug for Creds {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Creds")
            .field("consumer_api_key", &"xxx")
            .field(
                "consumer_api_secret",
                &self.consumer_api_secret.as_ref().map_or("", |_| "xxx"),
            )
            .field(
                "access_token",
                &self.access_token.as_ref().map_or("", |_| "xxx"),
            )
            .field(
                "token_secret",
                &self.token_secret.as_ref().map_or("", |_| "xxx"),
            )
            .finish()
    }
}

// Base expected response body to be returned from the API
#[derive(Deserialize, Debug)]
struct ResponseBody<ResponseType> {
    #[serde(rename = "Code")]
    code: u32,

    #[serde(rename = "Message")]
    message: String,

    #[serde(rename = "Response")]
    response: Option<ResponseType>,
}

impl<ResponseType> ResponseBody<ResponseType> {
    // Determine if the code returned in the response body is a success based on SmugMug API
    // Docs.  Codes not in ApiErrorCodes are errors, so the caller keeps SmugMug's message.
    fn is_success(&self) -> bool {
        use ApiErrorCodes as E;
        matches!(
            ApiErrorCodes::try_from(self.code),
            Ok(E::Accepted
                | E::Ok
                | E::CreatedSuccessfully
                | E::MovedPermanently
                | E::MovedTemporarily)
        )
    }
}

// Used for handling retrieval of pages for multi page requests
#[derive(Deserialize, Debug)]
pub(crate) struct Pages {
    // #[serde(rename = "Total")]
    // pub(crate) total: u64,

    // #[serde(rename = "Start")]
    // pub(crate) start: u64,

    // #[serde(rename = "Count")]
    // pub(crate) count: u64,

    // #[serde(rename = "RequestedCount")]
    // pub(crate) requested_count: u64,

    // #[serde(rename = "FirstPage")]
    // pub(crate) first_path: String,

    // #[serde(rename = "LastPage")]
    // pub(crate) last_page: String,
    #[serde(rename = "NextPage")]
    pub(crate) next_page: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn query(url: &url::Url) -> Vec<(String, String)> {
        url.query_pairs().into_owned().collect()
    }

    #[test]
    fn first_page_url_gets_params() {
        let url = api_url_with_params(
            "/api/v2/album/pJk78v!images",
            &[("_expand", "ImageMetadata"), ("_verbosity", "1")],
        )
        .unwrap();
        assert_eq!(url.path(), "/api/v2/album/pJk78v!images");
        assert_eq!(
            query(&url),
            vec![
                ("_expand".to_string(), "ImageMetadata".to_string()),
                ("_verbosity".to_string(), "1".to_string())
            ]
        );
    }

    #[test]
    fn repeated_param_is_added_once() {
        let url = api_url_with_params(
            "/api/v2/node/x!children",
            &[("_verbosity", "1"), ("_verbosity", "2")],
        )
        .unwrap();
        assert_eq!(
            query(&url),
            vec![("_verbosity".to_string(), "1".to_string())]
        );
    }

    #[test]
    fn unknown_response_code_is_an_error() {
        let body = |code| ResponseBody::<()> {
            code,
            message: String::new(),
            response: None,
        };
        assert!(body(200).is_success());
        assert!(body(301).is_success());
        assert!(!body(404).is_success());
        // Not in ApiErrorCodes
        assert!(!body(422).is_success());
        assert!(!body(409).is_success());
    }

    // NextPage as SmugMug returns it: start/count/_expand kept, _expandmethod/_verbosity dropped
    #[test]
    fn next_page_url_gets_missing_params_back() {
        let url = api_url_with_params(
            "/api/v2/album/pJk78v!images?count=2&_expand=ImageMetadata&start=3",
            &[
                ("_expand", "ImageMetadata"),
                ("_expandmethod", "inline"),
                ("count", "1000"),
                ("_verbosity", "1"),
            ],
        )
        .unwrap();
        assert_eq!(
            query(&url),
            vec![
                ("count".to_string(), "2".to_string()),
                ("_expand".to_string(), "ImageMetadata".to_string()),
                ("start".to_string(), "3".to_string()),
                ("_expandmethod".to_string(), "inline".to_string()),
                ("_verbosity".to_string(), "1".to_string())
            ]
        );
    }

    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    #[tokio::test]
    async fn writes_refuse_off_origin_urls_before_sending() {
        let client = Client::new(Creds::from_tokens(
            "ckey",
            Some("csec"),
            Some("atok"),
            Some("asec"),
        ));
        for res in [
            client
                .post::<serde_json::Value>("https://example.invalid/steal", b"{}".to_vec(), None)
                .await,
            client
                .patch::<serde_json::Value>("https://example.invalid/steal", b"{}".to_vec(), None)
                .await,
        ] {
            assert!(matches!(res.err().unwrap(), SmugMugError::InvalidInput(_)));
        }
    }
}
