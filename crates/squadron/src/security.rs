use axum::extract::Request;
use axum::http::header::{
    CACHE_CONTROL, CONTENT_SECURITY_POLICY, REFERRER_POLICY, X_CONTENT_TYPE_OPTIONS,
};
use axum::http::{HeaderName, HeaderValue};
use axum::middleware::Next;
use axum::response::Response;

/// Local-first lab: strict CSP, self-hosted assets only, nothing external.
/// The `/lane/…` proxy responses (a lane's own dev-server content) are
/// exempted from this header in `harden` — that content is the user's own
/// project page, not this app's UI.
pub const CSP: &str = "default-src 'self'; img-src 'self' data:; script-src 'self'; style-src 'self'; connect-src 'self'; form-action 'self'; base-uri 'self'; object-src 'none'; frame-ancestors 'self'";

/// Review F15 #12: the service is HTTPS-only behind Fly, so tell browsers to
/// stop trying plain HTTP.
const HSTS: &str = "max-age=31536000; includeSubDomains";

pub async fn harden(req: Request, next: Next) -> Response {
    // Static assets are immutable-ish and already carry their own
    // `max-age` from the static handler; do not clobber it with no-store.
    let path = req.uri().path().to_owned();
    let cache_exempt = path.starts_with("/static/");
    // The lane proxy pipes the lane's OWN dev-server content (the user's
    // project page): this app's CSP must not be imposed on it.
    let csp_exempt = path.starts_with("/lane/");
    let mut res = next.run(req).await;
    let headers = res.headers_mut();
    if !csp_exempt {
        headers.insert(CONTENT_SECURITY_POLICY, HeaderValue::from_static(CSP));
    }
    headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    headers.insert(REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    headers.insert(
        HeaderName::from_static("strict-transport-security"),
        HeaderValue::from_static(HSTS),
    );
    if !cache_exempt {
        headers.insert(
            CACHE_CONTROL,
            HeaderValue::from_static("no-store, max-age=0"),
        );
    }
    headers.insert(
        HeaderName::from_static("x-frame-options"),
        HeaderValue::from_static("SAMEORIGIN"),
    );
    res
}
