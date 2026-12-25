use crate::init_tls_provider;
use crate::transport::ws_client::ServerEndpoint;
use anyhow::{Context, Result};
use relaydesk_proto::{
    CreateSessionRequest, CreateSessionResponse, DeviceInfo, DeviceListResponse, LoginRequest,
    LoginResponse,
};
use std::time::Duration;

#[derive(Clone)]
pub struct RelayApiClient {
    endpoint: ServerEndpoint,
    agent: ureq::Agent,
}

impl RelayApiClient {
    pub fn new(endpoint: ServerEndpoint) -> Result<Self> {
        init_tls_provider();
        let mut builder = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(15)));
        if let Some(proxy_url) = endpoint
            .http_proxy
            .as_deref()
            .filter(|s| !s.trim().is_empty())
        {
            let proxy = ureq::Proxy::new(proxy_url)
                .with_context(|| format!("invalid proxy url: {proxy_url}"))?;
            builder = builder.proxy(Some(proxy));
        }
        let agent = ureq::Agent::new_with_config(builder.build());
        Ok(Self { endpoint, agent })
    }

    pub fn endpoint(&self) -> &ServerEndpoint {
        &self.endpoint
    }

    pub async fn login(&self, username: &str, password: &str) -> Result<LoginResponse> {
        let agent = self.agent.clone();
        let url = self.endpoint.http_url("/api/login");
        let body = LoginRequest {
            username: username.to_string(),
            password: password.to_string(),
        };
        tokio::task::spawn_blocking(move || -> Result<LoginResponse> {
            let mut resp = agent
                .post(&url)
                .send_json(&body)
                .context("login request failed")?;
            resp.body_mut()
                .read_json::<LoginResponse>()
                .context("invalid login response JSON")
        })
        .await
        .context("login worker task panicked")?
    }

    pub async fn list_devices(&self, auth_token: &str) -> Result<Vec<DeviceInfo>> {
        let agent = self.agent.clone();
        let url = self.endpoint.http_url("/api/devices");
        let auth = format!("Bearer {auth_token}");
        tokio::task::spawn_blocking(move || -> Result<Vec<DeviceInfo>> {
            let mut resp = agent
                .get(&url)
                .header("Authorization", &auth)
                .call()
                .context("list_devices request failed")?;
            let list = resp
                .body_mut()
                .read_json::<DeviceListResponse>()
                .context("invalid list_devices response JSON")?;
            Ok(list.devices)
        })
        .await
        .context("list_devices worker task panicked")?
    }

    pub async fn create_session(
        &self,
        auth_token: &str,
        target_device_id: &str,
    ) -> Result<CreateSessionResponse> {
        let agent = self.agent.clone();
        let url = self.endpoint.http_url("/api/sessions");
        let auth = format!("Bearer {auth_token}");
        let body = CreateSessionRequest {
            target_device_id: target_device_id.to_string(),
        };
        tokio::task::spawn_blocking(move || -> Result<CreateSessionResponse> {
            let mut resp = agent
                .post(&url)
                .header("Authorization", &auth)
                .send_json(&body)
                .context("create_session request failed")?;
            resp.body_mut()
                .read_json::<CreateSessionResponse>()
                .context("invalid create_session response JSON")
        })
        .await
        .context("create_session worker task panicked")?
    }
}
