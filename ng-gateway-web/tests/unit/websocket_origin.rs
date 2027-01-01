use super::{header, Authentication, Duration, Streams, Version, WebError};
use actix_web::test::TestRequest;
use std::error::Error;

#[test]
fn an_http2_ticket_and_http1_upgrade_resolve_the_same_gateway_origin() -> Result<(), Box<dyn Error>>
{
    let streams = Streams::new(Authentication::default(), Duration::from_secs(1))?;
    for (authority, origin) in [
        ("gateway.lan:8978", "http://gateway.lan:8978"),
        ("GATEWAY.lan:80", "http://gateway.lan"),
        ("[::1]:8978", "http://[::1]:8978"),
    ] {
        let ticket = TestRequest::post()
            .version(Version::HTTP_2)
            .uri(&format!("http://{authority}/api/auth/ws-ticket"))
            .insert_header((header::ORIGIN, origin))
            .to_http_request();
        assert!(!ticket.headers().contains_key(header::HOST));
        let upgrade = TestRequest::get()
            .uri("/api/ws/metrics")
            .insert_header((header::HOST, authority))
            .insert_header((header::ORIGIN, origin))
            .to_http_request();
        assert_eq!(streams.origin(&ticket)?, origin);
        assert_eq!(streams.origin(&upgrade)?, origin);
    }
    Ok(())
}

#[test]
fn ambiguous_or_foreign_origins_never_gain_a_ticket_from_forwarding_headers(
) -> Result<(), Box<dyn Error>> {
    const ORIGIN: &str = "http://gateway.lan";
    let streams = Streams::new(Authentication::default(), Duration::from_secs(1))?;
    let ticket = || {
        TestRequest::post()
            .version(Version::HTTP_2)
            .uri("http://gateway.lan/api/auth/ws-ticket")
            .insert_header((header::ORIGIN, ORIGIN))
    };
    assert_eq!(
        streams.origin(
            &ticket()
                .insert_header((header::HOST, "GATEWAY.lan:80"))
                .to_http_request()
        )?,
        ORIGIN
    );
    for request in [
        ticket().insert_header((header::HOST, "other.lan")),
        ticket().insert_header((header::HOST, "gateway.lan:81")),
        ticket().insert_header((header::HOST, "user@gateway.lan")),
        ticket().append_header((header::ORIGIN, ORIGIN)),
        ticket()
            .append_header((header::HOST, "gateway.lan"))
            .append_header((header::HOST, "gateway.lan")),
        ticket()
            .insert_header((header::ORIGIN, "https://gateway.lan"))
            .insert_header(("x-forwarded-proto", "https")),
        ticket()
            .insert_header((header::ORIGIN, "http://other.lan"))
            .insert_header(("x-forwarded-host", "other.lan")),
        TestRequest::post()
            .uri("http://gateway.lan/api/auth/ws-ticket")
            .insert_header((header::ORIGIN, ORIGIN)),
        TestRequest::post()
            .version(Version::HTTP_2)
            .uri("/api/auth/ws-ticket")
            .insert_header((header::ORIGIN, ORIGIN)),
    ] {
        assert!(matches!(
            streams.origin(&request.to_http_request()),
            Err(WebError::Forbidden(_))
        ));
    }
    Ok(())
}

#[test]
fn a_declared_proxy_has_exact_origin_access_but_cannot_replace_the_target(
) -> Result<(), Box<dyn Error>> {
    let settings = Authentication {
        allowed_ws_origins: vec!["https://plant.lan".into()],
        ..Authentication::default()
    };
    let streams = Streams::new(settings, Duration::from_secs(1))?;
    let request = |origin: &'static str| {
        TestRequest::post()
            .version(Version::HTTP_2)
            .uri("http://internal.lan/api/auth/ws-ticket")
            .insert_header((header::ORIGIN, origin))
    };
    assert_eq!(
        streams.origin(&request("https://plant.lan").to_http_request())?,
        "https://plant.lan"
    );
    for invalid in [
        request("https://plant.lan:8443"),
        request("https://plant.lan").insert_header((header::HOST, "other.lan")),
    ] {
        assert!(matches!(
            streams.origin(&invalid.to_http_request()),
            Err(WebError::Forbidden(_))
        ));
    }
    Ok(())
}

#[tokio::test]
async fn retirement_requires_the_last_connection_and_acknowledgement() -> Result<(), Box<dyn Error>>
{
    let streams = Streams::new(Authentication::default(), Duration::from_secs(1))?;
    assert!(streams.confirm_retirement().is_err());
    let connection = streams.capacity.try_acquire()?;
    let pending = streams.traffic.await_acknowledgement();
    streams.stop().await?;
    assert!(streams.confirm_retirement().is_err());
    drop(connection);
    assert!(streams.confirm_retirement().is_err());
    drop(pending);
    streams.confirm_retirement()?;
    Ok(())
}
