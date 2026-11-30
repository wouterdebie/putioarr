use anyhow::Result;
use serde::Serialize;
use std::{fs, io::Write, path::Path, time::Duration};
use tinytemplate::TinyTemplate;
use tokio::time::sleep;

use crate::services;

static TEMPLATE: &str = r#"# Required. Username and password that sonarr/radarr use to connect to the proxy
username = "myusername"
password = "mypassword"

# Required. Directory where the proxy will download files to. This directory has to be readable by
# sonarr/radarr in order to import downloads
download_directory = "/path/to/downloads"

# Optional bind address, default "0.0.0.0"
bind_address = "0.0.0.0"

# Optional TCP port, default 9091
port = 9091

# Optional log level, default "info"
loglevel = "info"

# Optional UID, default 1000. Change the owner of the downloaded files to this UID. Requires root.
uid = 1000

# Optional polling interval in secs, default 10.
polling_interval = 10

# Optional. Give up watching a transfer for import after this many seconds, default 7200 (2h).
# Bounds the per-transfer import-watch loop so a transfer that never fully imports (e.g. one
# containing a sample the *arr won't import) can't accumulate and eventually stall downloads.
# Set to 0 to disable (watch indefinitely).
import_timeout_secs = 7200

# Optional skip directories when downloading, default ["sample", "extras"]
skip_directories = ["sample", "extras"]

# Optional. When false (default), only download transfers that putioarr added on
# behalf of an *arr. Transfers added directly on put.io (e.g. a manual Watch List)
# are ignored, so the account can be shared and putioarr won't hang on seeding
# transfers. Set to true to download every transfer on the account.
download_unmanaged = false

# Optional. When false (default), locally downloaded files are deleted after the
# *arr imports them. Set to true to keep them in download_directory instead (put.io
# transfers/files are still cleaned up as usual).
keep_downloads = false

# Optional. How many minutes put.io may seed a transfer putioarr added, once the
# *arr has imported it. putioarr then stops the seeding, removes the transfer and
# frees its space on put.io. put.io has no seeding limit of its own, and seeds
# private torrents for 15 days. 0 stops right after the import. On a private
# tracker, set at least its minimum seeding time, or it counts as a hit-and-run.
# Not set (default): seed for as long as put.io does.
# max_seeding_minutes = 4320

# Optional, default false. When true, archives (put.io type ARCHIVE: RAR parts,
# zip, 7z) are downloaded too, for an extractor such as Unpackerr pointed at
# download_directory to unpack. Only enable this if you run one.
download_archives = false

# Optional. put.io folder ids to scan for *orphaned* completed files: files that
# were downloaded but whose transfer record no longer exists (e.g. put.io's
# "clear completed transfers" removes the transfer but leaves the file). Such
# files are never surfaced by transfers/list, so they'd otherwise be stranded.
# Any video file here that isn't already imported is pulled like a normal
# download and deleted from put.io once the *arr imports it, unless it belongs
# to an active transfer putioarr added. That includes files from transfers you
# added on put.io yourself. Empty (default) disables this.
# watch_folders = [123456789]

# Optional. How often (seconds) to scan watch_folders, default 60. Each scan
# lists every configured folder on put.io; raise it to reduce API traffic.
# watch_folder_interval_secs = 60

# Optional number of orchestration workers, default 10. Unless there are many changes coming from
# put.io, you shouldn't have to touch this number. 10 is already overkill.
orchestration_workers = 10

# Optional number of download workers, default 4. This controls how many downloads we run in parallel.
download_workers = 4

[putio]
# Required. Putio API key. You can generate one using `putioarr get-token`
api_key =  "{putio_api_key}"

# Both [sonarr] and [radarr] are optional, but you'll need at least one of them
[sonarr]
url = "http://mysonarrhost:8989/sonarr"
# Can be found in Settings -> General
api_key = "MYSONARRAPIKEY"
# Optional category/subdirectory for Sonarr downloads (e.g., "tv" or "shows")
# This should match the category configured in Sonarr's download client settings
category = "tv"

[radarr]
url = "http://myradarrhost:7878/radarr"
# Can be found in Settings -> General
api_key = "MYRADARRAPIKEY"
# Optional category/subdirectory for Radarr downloads (e.g., "movies")
# This should match the category configured in Radarr's download client settings
category = "movies"

[whisparr]
url = "http://mywhisparrhost:6969/radarr"
# Can be found in Settings -> General
api_key = "MYWHISPARRAPIKEY"
# Optional category/subdirectory for Whisparr downloads (e.g., "adult")
# This should match the category configured in Whisparr's download client settings
category = "adult"

[lidarr]
url = "http://mylidarrhost:8686/lidarr"
# Can be found in Settings -> General
api_key = "MYLIDARRAPIKEY"
# Optional category/subdirectory for Lidarr downloads (e.g., "music")
category = "music"

# Additional *arr instances can be added under [arrs.<name>] with any name.
# They behave identically to [sonarr]/[radarr]/[whisparr]/[lidarr]; use
# `type` to pick the flavor (defaults to inferring from the section name).
# Useful for running multiple Sonarr/Radarr/Whisparr/Lidarr instances side by side.
# [arrs.whisparrv2]
# type = "whisparr"
# url = "http://whis.lan:6969/whisparr"
# api_key = "MYWHISPARRV2APIKEY"
# category = "whistwo"
#
# [arrs.whisparrv3]
# type = "whisparr"
# url = "http://docker.lan:6969/whisparr/"
# api_key = "MYWHISPARRV3APIKEY"
# category = "whisthree"

"#;

#[derive(Serialize)]
struct Context {
    putio_api_key: String,
}

pub async fn generate_config(config_path: &str) -> Result<()> {
    println!("Generating config {}", config_path);
    let putio_api_key = get_token().await?;

    let mut tt = TinyTemplate::new();
    tt.add_template("config", TEMPLATE)?;

    let context = Context { putio_api_key };

    let rendered = tt.render("config", &context)?;

    if Path::new(&config_path).exists() {
        println!("Backing up config {}", config_path);
        fs::rename(config_path, format!("{}.bak", config_path))?;
    }
    println!("Writing {}", config_path);
    let mut file = fs::File::create(config_path)?;
    file.write_all(rendered.as_bytes())?;
    file.flush()?;
    drop(file);

    Ok(())
}

pub async fn get_token() -> Result<String> {
    println!();
    // Create new OOB code and prompt user to link
    let oob_code = services::putio::get_oob().await.expect("fetching OOB code");
    println!(
        "Go to https://put.io/link and enter the code: {:#?}",
        oob_code
    );
    println!("Waiting for token...");

    // Every three seconds, check if the OOB code was linked to the user's account
    let three_seconds = Duration::from_secs(3);

    loop {
        sleep(three_seconds).await;

        let get_oauth_token_result = services::putio::check_oob(oob_code.clone()).await;

        match get_oauth_token_result {
            Ok(token) => {
                println!("Put.io API token: {token}");
                return Ok(token);
            }
            Err(_error) => {
                continue;
            }
        };
    }
}
