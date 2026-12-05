//! Original log download route, real isolated settings/files, native producer and reader.
//! No Gateway, native protocol/session, authority or accepted gzip/H2 reset is executed.

use super::{
    super::device::fixture::{web_owner, OwnedSystem},
    SettingsRead,
};
use crate::ingress::{self, ApiJsonLimits};
use actix_web::{
    http::{header, StatusCode},
    middleware::from_fn,
    test as http_test, web, App,
};
use http_test::TestRequest;
use ng_gateway_domain::{lifecycle::ApplicationReadiness, settings::Settings};
use ng_gateway_runtime::allocation::Shared;
use std::{
    error::Error,
    fs::{self, File},
    io::{Cursor, Read},
    time::Duration,
};
use tokio::{task, time};
use web::Data;
use zip::ZipArchive;

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

struct Ready;

impl ApplicationReadiness for Ready {
    fn is_ready(&self) -> bool {
        true
    }
}

#[test]
fn original_log_api_preserves_zip_values_order_utf8_and_recovers_after_refusal_and_disconnect(
) -> TestResult {
    OwnedSystem::new().block_on(async {
        let directory = tempfile::tempdir()?;
        let logs = directory.path().join("logs");
        fs::create_dir(&logs)?;
        fs::write(logs.join("first.log"), b"first\n")?;
        fs::write(logs.join("second.log"), "第二条\n".as_bytes())?;
        fs::write(logs.join(".private.log"), b"hidden")?;
        let settings_path = directory.path().join("gateway.toml");
        fs::write(
            &settings_path,
            format!(
                "[logging.output.file]\ndir = {}\n",
                serde_json::to_string(&logs.to_string_lossy())?
            ),
        )?;
        let settings = Settings::new(settings_path.to_string_lossy().into_owned())?;
        let json = ApiJsonLimits::try_from(&settings)?.management;
        let owner = web_owner()?;
        let original = owner.allocation_budget().clone();
        let readiness =
            Shared::try_new(&original, || Ready)?.map(|ready| ready as &dyn ApplicationReadiness);
        let app = http_test::init_service(
            App::new()
                .app_data(owner.clone())
                .app_data(Data::new(SettingsRead::new(&settings, readiness)))
                .app_data(json)
                .wrap(from_fn(ingress::capture_arrival))
                .service(web::scope("/api/system").configure(super::configure_routes)),
        )
        .await;
        let route = "/api/system/settings/logging_files/download";
        let request = TestRequest::post()
            .uri(route)
            .set_json(serde_json::json!({"files":["second.log","first.log","second.log"]}))
            .to_request();
        let response = http_test::call_service(&app, request).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response
                .headers()
                .get(header::CONTENT_ENCODING)
                .ok_or("encoding absent")?,
            "identity"
        );
        assert_eq!(
            response
                .headers()
                .get(header::CACHE_CONTROL)
                .ok_or("cache policy absent")?,
            "no-transform"
        );
        let bytes = http_test::read_body(response).await;
        let mut archive = ZipArchive::new(Cursor::new(bytes))?;
        assert_eq!(archive.len(), 2);
        for (index, name, expected) in [(0, "second.log", "第二条\n"), (1, "first.log", "first\n")]
        {
            let mut file = archive.by_index(index)?;
            assert_eq!(&*file.name()?, name);
            let mut value = String::new();
            file.read_to_string(&mut value)?;
            assert_eq!(value, expected);
        }
        drop(archive);
        for (files, expected) in [
            (vec!["../first.log"], StatusCode::BAD_REQUEST),
            (vec![".private.log"], StatusCode::BAD_REQUEST),
            (vec!["missing.log"], StatusCode::NOT_FOUND),
        ] {
            let response = http_test::call_service(
                &app,
                TestRequest::post()
                    .uri(route)
                    .set_json(serde_json::json!({"files":files}))
                    .to_request(),
            )
            .await;
            assert_eq!(response.status(), expected);
            drop(http_test::read_body(response).await);
        }
        // A sparse real file fills the existing 32x64KiB queue without a large input allocation.
        File::create(logs.join("large.log"))?.set_len(4 * 1024 * 1024)?;
        let response = http_test::call_service(
            &app,
            TestRequest::post()
                .uri(route)
                .set_json(serde_json::json!({"files":["large.log"]}))
                .to_request(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        time::timeout(Duration::from_secs(2), async {
            while original.used_bytes() < 2 * 1024 * 1024 {
                task::yield_now().await;
            }
        })
        .await?;
        drop(response); // Close the actual response receiver while its native writer is backpressured.
        let response = http_test::call_service(
            &app,
            TestRequest::post()
                .uri(route)
                .set_json(serde_json::json!({"files":["first.log"]}))
                .to_request(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let mut archive = ZipArchive::new(Cursor::new(http_test::read_body(response).await))?;
        assert_eq!(archive.len(), 1);
        let mut value = String::new();
        archive.by_index(0)?.read_to_string(&mut value)?;
        assert_eq!(value, "first\n");
        drop(archive);
        drop(app);
        time::timeout(Duration::from_secs(2), owner.stop()).await??;
        assert!(owner.is_retired());
        Ok(())
    })
}
