use crate::init_tls_provider;
use crate::transport::ws_client::ServerEndpoint;
use anyhow::{Context, Result};
use relaydesk_proto::{
    CreateSessionRequest, CreateSessionResponse, DeviceInfo, DeviceListResponse, LoginRequest,
    LoginResponse,
};

#[derive(Clone)]
pub struct RelayApiClient {
    endpoint: ServerEndpoint,
    http: reqwest::Client,
}

impl RelayApiClient {
    pub fn new(endpoint: ServerEndpoint) -> Result<Self> {
        init_tls_provider();
        let mut builder = reqwest::Client::builder().timeout(std::time::Duration::from_secs(15));
        if let Some(proxy_url) = endpoint
            .http_proxy
            .as_deref()
            .filter(|s| !s.trim().is_empty())
        {
            let proxy = reqwest::Proxy::all(proxy_url)
                .with_context(|| format!("invalid proxy url: {proxy_url}"))?;
            builder = builder.proxy(proxy);
        }
        let http = builder.build()?;
        Ok(Self { endpoint, http })
    }

    pub fn endpoint(&self) -> &ServerEndpoint {
        &self.endpoint
    }

    pub async fn login(&self, username: &str, password: &str) -> Result<LoginResponse> {
        let resp = self
            .http
            .post(self.endpoint.http_url("/api/login"))
            .json(&LoginRequest {
                username: username.to_string(),
                password: password.to_string(),
            })
            .send()
            .await
            .context("login request failed")?
            .error_for_status()
            .context("login rejected by server")?
            .json::<LoginResponse>()
            .await?;
        Ok(resp)
    }

    pub async fn list_devices(&self, auth_token: &str) -> Result<Vec<DeviceInfo>> {
        let resp = self
            .http
            .get(self.endpoint.http_url("/api/devices"))
            .bearer_auth(auth_token)
            .send()
            .await
            .context("list_devices request failed")?
            .error_for_status()
            .context("list_devices rejected by server")?
            .json::<DeviceListResponse>()
            .await?;
        Ok(resp.devices)
    }

    pub async fn create_session(
        &self,
        auth_token: &str,
        target_device_id: &str,
    ) -> Result<CreateSessionResponse> {
        let resp = self
            .http
            .post(self.endpoint.http_url("/api/sessions"))
            .bearer_auth(auth_token)
            .json(&CreateSessionRequest {
                target_device_id: target_device_id.to_string(),
            })
            .send()
            .await
            .context("create_session request failed")?
            .error_for_status()
            .context("create_session rejected by server")?
            .json::<CreateSessionResponse>()
            .await?;
        Ok(resp)
    }
}
