#[macro_use]
extern crate serde;
use std::env;

use futures::TryStreamExt;
#[cfg(feature = "auth-oauth2")]
use pulsar::authentication::oauth2::OAuth2Authentication;
use pulsar::{
    authentication::basic::BasicAuthentication, Authentication, Consumer, DeserializeMessage,
    Payload, Pulsar, SubType, TokioExecutor,
};

#[derive(Serialize, Deserialize)]
struct TestData {
    data: String,
}

impl DeserializeMessage for TestData {
    type Output = Result<TestData, serde_json::Error>;

    fn deserialize_message(payload: &Payload) -> Self::Output {
        serde_json::from_slice(&payload.data)
    }
}

#[tokio::main]
async fn main() -> Result<(), pulsar::Error> {
    env_logger::init();

    let addr = env::var("PULSAR_ADDRESS")
        .ok()
        .unwrap_or_else(|| "pulsar://127.0.0.1:6650".to_string());
    let topic = env::var("PULSAR_TOPIC")
        .ok()
        .unwrap_or_else(|| "non-persistent://public/default/test".to_string());

    let mut builder = Pulsar::builder(addr, TokioExecutor);

    if let Ok(token) = env::var("PULSAR_TOKEN") {
        let authentication = Authentication {
            name: "token".to_string(),
            data: token.into_bytes(),
        };

        builder = builder.with_auth(authentication);
    } else if let Ok(oauth2_cfg) = env::var("PULSAR_OAUTH2") {
        #[cfg(feature = "auth-oauth2")]
        {
            let config = serde_json::from_str(&oauth2_cfg)
                .map_err(|_| pulsar::Error::Custom("invalid OAuth2 configuration".into()))?;
            builder = builder.with_auth_provider(OAuth2Authentication::client_credentials(config));
        }
        #[cfg(not(feature = "auth-oauth2"))]
        {
            drop(oauth2_cfg);
            return Err(pulsar::Error::Custom(
                "PULSAR_OAUTH2 requires the auth-oauth2 feature".into(),
            ));
        }
    } else if let (Ok(username), Ok(password)) = (
        env::var("PULSAR_BASIC_USERNAME"),
        env::var("PULSAR_BASIC_PASSWORD"),
    ) {
        builder = builder.with_auth_provider(BasicAuthentication::new(&username, &password))
    }

    let pulsar: Pulsar<_> = builder.build().await?;

    let mut consumer: Consumer<TestData, _> = pulsar
        .consumer()
        .with_topic(topic)
        .with_consumer_name("test_consumer")
        .with_subscription_type(SubType::Exclusive)
        .with_subscription("test_subscription")
        .build()
        .await?;

    let mut counter = 0usize;
    while let Some(msg) = consumer.try_next().await? {
        consumer.ack(&msg).await?;
        log::info!("metadata: {:?}", msg.metadata());
        log::info!("id: {:?}", msg.message_id());
        let data = match msg.deserialize() {
            Ok(data) => data,
            Err(e) => {
                log::error!("could not deserialize message: {:?}", e);
                break;
            }
        };

        if data.data.as_str() != "data" {
            log::error!("Unexpected payload: {}", data.data);
            break;
        }
        counter += 1;
        log::info!("got {} messages", counter);

        if counter > 10 {
            consumer.close().await?;
            break;
        }
    }

    Ok(())
}
