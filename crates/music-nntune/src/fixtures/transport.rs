use crate::{Client, Error};

impl Client {
    /// Replace the HTTP transport in a synthetic playback fixture.
    pub fn with_fixture(
        mut self,
        capture: impl Fn(reqwest::Request) -> Result<reqwest::Response, Error> + Send + Sync + 'static,
    ) -> Self {
        self.capture = Some(Box::new(capture));
        self
    }
}
