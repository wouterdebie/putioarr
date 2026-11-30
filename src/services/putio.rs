use anyhow::{bail, Result};
use reqwest::multipart;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::{collections::HashMap, sync::OnceLock, time::Duration};

/// Shared, connection-pooled HTTP client for all put.io API calls. Building a
/// fresh `reqwest::Client` per request (as the code did before) means no
/// connection reuse; under load — e.g. resuming a large account, where targets
/// are generated for every transfer — that churns through sockets/file
/// descriptors and requests start hanging. Reuse one pooled client instead.
fn http_client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(30))
            .build()
            .expect("building shared put.io client")
    })
}

#[derive(Debug, Clone, Deserialize)]
pub struct PutIOTransfer {
    pub id: u64,
    pub hash: Option<String>,
    pub name: Option<String>,
    pub size: Option<i64>,
    pub downloaded: Option<i64>,
    pub finished_at: Option<String>,
    pub estimated_time: Option<i64>,
    pub status: String,
    pub started_at: Option<String>,
    pub error_message: Option<String>,
    pub file_id: Option<i64>,
    pub userfile_exists: bool,
    /// How long put.io has been seeding this transfer.
    pub seconds_seeding: Option<i64>,
}

impl PutIOTransfer {
    pub fn is_downloadable(&self) -> bool {
        self.file_id.is_some()
    }
}

#[derive(Debug, Deserialize)]
pub struct AccountInfoResponse {
}

pub async fn account_info(api_token: &str) -> Result<AccountInfoResponse> {
    let client = http_client();
    let response = client
        .get("https://api.put.io/v2/account/info")
        .header("authorization", format!("Bearer {}", api_token))
        .timeout(Duration::from_secs(30))
        .send()
        .await?;

    if !response.status().is_success() {
        bail!("Error getting put.io account info: {}", response.status());
    }

    Ok(response.json().await?)
}

#[derive(Debug, Deserialize)]
pub struct ListTransferResponse {
    pub transfers: Vec<PutIOTransfer>,
}

#[derive(Debug, Deserialize)]
pub struct GetTransferResponse {
    pub transfer: PutIOTransfer,
}

/// Returns the user's transfers.
pub async fn list_transfers(api_token: &str) -> Result<ListTransferResponse> {
    let client = http_client();
    let response = client
        .get("https://api.put.io/v2/transfers/list")
        .timeout(Duration::from_secs(30))
        .header("authorization", format!("Bearer {}", api_token))
        .send()
        .await?;

    if !response.status().is_success() {
        bail!("Error getting put.io transfers: {}", response.status());
    }

    Ok(response.json().await?)
}

pub async fn get_transfer(api_token: &str, transfer_id: u64) -> Result<GetTransferResponse> {
    let client = http_client();
    let response = client
        .get(format!("https://api.put.io/v2/transfers/{}", transfer_id))
        .timeout(Duration::from_secs(10))
        .header("authorization", format!("Bearer {}", api_token))
        .send()
        .await?;

    if !response.status().is_success() {
        bail!(
            "Error getting put.io transfer id:{}: {}",
            transfer_id,
            response.status()
        );
    }

    Ok(response.json().await?)
}

pub async fn remove_transfer(api_token: &str, transfer_id: u64) -> Result<()> {
    let client = http_client();
    let form = multipart::Form::new().text("transfer_ids", transfer_id.to_string());
    let response = client
        .post("https://api.put.io/v2/transfers/remove")
        .timeout(Duration::from_secs(10))
        .multipart(form)
        .header("authorization", format!("Bearer {}", api_token))
        .send()
        .await?;

    if !response.status().is_success() {
        bail!(
            "Error removing put.io transfer id:{}: {}",
            transfer_id,
            response.status()
        );
    }

    Ok(())
}

/// Cancels a transfer. On a seeding transfer this stops the seeding and keeps
/// the files, as Transfers > Cancel does on put.io (#59).
pub async fn cancel_transfer(api_token: &str, transfer_id: u64) -> Result<()> {
    let client = http_client();
    let form = multipart::Form::new().text("transfer_ids", transfer_id.to_string());
    let response = client
        .post("https://api.put.io/v2/transfers/cancel")
        .timeout(Duration::from_secs(10))
        .multipart(form)
        .header("authorization", format!("Bearer {}", api_token))
        .send()
        .await?;

    if !response.status().is_success() {
        bail!(
            "Error cancelling put.io transfer id:{}: {}",
            transfer_id,
            response.status()
        );
    }

    Ok(())
}

pub async fn delete_file(api_token: &str, file_id: i64) -> Result<()> {
    let client = http_client();
    let form = multipart::Form::new().text("file_ids", file_id.to_string());
    let response = client
        .post("https://api.put.io/v2/files/delete")
        .timeout(Duration::from_secs(10))
        .multipart(form)
        .header("authorization", format!("Bearer {}", api_token))
        .send()
        .await?;

    if !response.status().is_success() {
        bail!(
            "Error removing put.io file/direcotry id:{}: {}",
            file_id,
            response.status()
        );
    }

    Ok(())
}

pub async fn add_transfer(api_token: &str, url: &str) -> Result<()> {
    let client = http_client();
    let form = multipart::Form::new().text("url", url.to_string());
    let response = client
        .post("https://api.put.io/v2/transfers/add")
        .timeout(Duration::from_secs(10))
        .multipart(form)
        .header("authorization", format!("Bearer {}", api_token))
        .send()
        .await?;

    if !response.status().is_success() {
        bail!("Error adding url: {} to put.io: {}", url, response.status());
    }

    Ok(())
}

pub async fn upload_file(api_token: &str, bytes: &[u8]) -> Result<()> {
    let client = http_client();
    let file_part = multipart::Part::bytes(bytes.to_owned()).file_name("foo.torrent");

    let form = reqwest::multipart::Form::new()
        .part("file", file_part)
        .text("filename", "foo.torrent");

    let response = client
        .post("https://upload.put.io/v2/files/upload")
        .timeout(Duration::from_secs(10))
        .header("authorization", format!("Bearer {}", api_token))
        .multipart(form)
        .send()
        .await?;

    if !response.status().is_success() {
        bail!("Error uploading file to put.io: {}", response.status());
    }
    // Todo: error if invalid request
    Ok(())
}
#[derive(Debug, Serialize, Deserialize)]
pub struct ListFileResponse {
    pub files: Vec<FileResponse>,
    pub parent: FileResponse,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct FileResponse {
    pub content_type: String,
    pub id: i64,
    pub name: String,
    pub file_type: String,
    #[serde(default)]
    pub size: i64,
}

pub async fn list_files(api_token: &str, file_id: i64) -> Result<ListFileResponse> {
    let client = http_client();
    let response = client
        .get(format!(
            "https://api.put.io/v2/files/list?parent_id={}",
            file_id
        ))
        .timeout(Duration::from_secs(30))
        .header("authorization", format!("Bearer {}", api_token))
        .timeout(Duration::from_secs(30))
        .send()
        .await?;

    if !response.status().is_success() {
        bail!(
            "Error listing put.io file/direcotry id:{}: {}",
            file_id,
            response.status()
        );
    }

    Ok(response.json().await?)
}

#[derive(Debug, Serialize, Deserialize)]
pub struct URLResponse {
    pub url: String,
}

pub async fn url(api_token: &str, file_id: i64) -> Result<String> {
    let client = http_client();
    let response = client
        .get(format!("https://api.put.io/v2/files/{}/url", file_id))
        .timeout(Duration::from_secs(30))
        .header("authorization", format!("Bearer {}", api_token))
        .timeout(Duration::from_secs(30))
        .send()
        .await?;

    if !response.status().is_success() {
        bail!(
            "Error getting url for put.io file id:{}: {}",
            file_id,
            response.status()
        );
    }

    Ok(response.json::<URLResponse>().await?.url)
}

/// Returns a new OOB code.
pub async fn get_oob() -> Result<String> {
    let response = reqwest::get("https://api.put.io/v2/oauth2/oob/code?app_id=6487").await?;

    if !response.status().is_success() {
        bail!("Error getting put.io OOB: {}", response.status());
    }

    let j = response.json::<HashMap<String, String>>().await?;

    Ok(j.get("code").expect("fetching OOB code").to_string())
}

/// Returns new OAuth token if the OOB code is linked to the user's account.
pub async fn check_oob(oob_code: String) -> Result<String> {
    let response = reqwest::get(format!(
        "https://api.put.io/v2/oauth2/oob/code/{}",
        oob_code
    ))
    .await?;

    if !response.status().is_success() {
        bail!(
            "Error checking put.io OOB {}: {}",
            oob_code,
            response.status()
        );
    }
    let j = response.json::<HashMap<String, String>>().await?;

    Ok(j.get("oauth_token")
        .expect("deserializing OAuth token")
        .to_string())
}

/// Fetches a value from put.io's per-user, per-app key-value config store.
///
/// Returns `Ok(None)` if the key has not been set. This store is owned by
/// put.io and persists across restarts, which makes it a good place to keep
/// putioarr's transfer state.
pub async fn get_config_value<T: DeserializeOwned>(
    api_token: &str,
    key: &str,
) -> Result<Option<T>> {
    #[derive(Deserialize)]
    struct ConfigValueResponse<T> {
        value: Option<T>,
    }

    let client = http_client();
    let response = client
        .get(format!("https://api.put.io/v2/config/{}", key))
        .timeout(Duration::from_secs(10))
        .header("authorization", format!("Bearer {}", api_token))
        .send()
        .await?;

    if !response.status().is_success() {
        bail!(
            "Error getting put.io config key {}: {}",
            key,
            response.status()
        );
    }

    Ok(response.json::<ConfigValueResponse<T>>().await?.value)
}

/// Stores a value in put.io's per-user, per-app key-value config store.
pub async fn set_config_value<T: Serialize>(api_token: &str, key: &str, value: &T) -> Result<()> {
    let client = http_client();
    let body = serde_json::json!({ "value": value });
    let response = client
        .put(format!("https://api.put.io/v2/config/{}", key))
        .timeout(Duration::from_secs(10))
        .header("authorization", format!("Bearer {}", api_token))
        .json(&body)
        .send()
        .await?;

    if !response.status().is_success() {
        bail!(
            "Error setting put.io config key {}: {}",
            key,
            response.status()
        );
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_transfer_reads_its_seeding_time_when_put_io_sends_it() {
        let seeding: PutIOTransfer = serde_json::from_str(
            r#"{"id": 1, "status": "SEEDING", "userfile_exists": true,
                "seconds_seeding": 5400}"#,
        )
        .unwrap();
        assert_eq!(seeding.seconds_seeding, Some(5400));

        let without: PutIOTransfer = serde_json::from_str(
            r#"{"id": 1, "status": "SEEDING", "userfile_exists": true,
                "seconds_seeding": null}"#,
        )
        .unwrap();
        assert_eq!(without.seconds_seeding, None);
    }
}
