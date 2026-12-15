use std::time::Duration;

pub struct Delay;

impl Delay {
    pub async fn new(duration: Duration) {
        dioxus_sdk_time::sleep(duration).await;
    }
}
