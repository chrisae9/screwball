use cookie::SameSite;
use screwball::session::session_cookie;
use uuid::Uuid;

#[test]
fn session_cookie_is_secure_http_only_samesite_lax() {
    let cookie = session_cookie(Uuid::new_v4());
    assert_eq!(
        cookie.secure(),
        Some(true),
        "session cookie must set Secure"
    );
    assert_eq!(
        cookie.http_only(),
        Some(true),
        "session cookie must be HttpOnly"
    );
    assert_eq!(cookie.same_site(), Some(SameSite::Lax));
    assert_eq!(cookie.path(), Some("/"));
}
