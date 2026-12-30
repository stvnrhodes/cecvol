use cecvol::action::fulfillment::FulfillmentHandler;
use cecvol::gamemode::GameModeController;
use cecvol::lgip;
use cecvol::oauth;
use cecvol::server::{self, AppState};
use cecvol::tv;

use clap::Parser;
use log::{info, warn};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

#[derive(Parser, Debug)]
#[command(author, version, about, long_about = None)]
struct Args {
    /// Address to listen on
    #[arg(long, default_value = "0.0.0.0:8080")]
    http_addr: String,

    /// Use an in-memory fake TV instead of connecting to a real LG TV.
    #[arg(long)]
    use_fake_tv: bool,

    /// Hostname or IP address of the LG TV.
    #[arg(long, env = "LG_ADDR", default_value = "LGWebOSTV.local")]
    lg_addr: String,

    /// Keycode for pairing the LG tv with the server.
    #[arg(long, env = "LG_KEYCODE")]
    lg_keycode: Option<String>,

    /// TV MAC address for WoL, in xx:xx:xx:xx:xx:xx form.
    #[arg(long, env = "LG_MAC_ADDR")]
    lg_mac_addr: Option<String>,

    /// Server MAC address for WoL, in xx:xx:xx:xx:xx:xx form (required when --gamemode-addr is set).
    #[arg(long, env = "SERVER_MAC_ADDR")]
    server_mac_addr: Option<String>,

    /// OAuth 2.0 client ID for Google Home Cloud-to-Cloud account linking.
    #[arg(long, env = "OAUTH_CLIENT_ID")]
    oauth_client_id: Option<String>,

    /// Path to file containing the OAuth 2.0 client secret for Google Home Cloud-to-Cloud account linking (min 32 bytes).
    #[arg(long, env = "OAUTH_CLIENT_SECRET_FILE")]
    oauth_client_secret_file: Option<PathBuf>,

    /// Path to file containing the separate HMAC signing key for OAuth tokens (min 32 bytes; rotate to revoke all tokens).
    #[arg(long, env = "OAUTH_SIGNING_KEY_FILE")]
    oauth_signing_key_file: Option<PathBuf>,

    /// Google Home Developer Console project ID (automatically allows Google's prod + sandbox OAuth redirect URIs).
    #[arg(long, env = "GOOGLE_PROJECT_ID")]
    google_project_id: Option<String>,

    /// Additional allowed OAuth redirect URIs (comma-separated).
    #[arg(long, env = "OAUTH_REDIRECT_URIS", value_delimiter = ',')]
    oauth_redirect_uri: Vec<String>,

    /// Default relative volume step size advertised to Google Home.
    #[arg(long, env = "VOLUME_STEP_SIZE", default_value_t = 1)]
    volume_step_size: i32,

    /// Address (host:port) of the remote host HTTP control daemon.
    #[arg(long, env = "GAMEMODE_ADDR")]
    gamemode_addr: Option<String>,
}

fn parse_mac(s: &str) -> Result<[u8; 6], Box<dyn std::error::Error>> {
    let mut mac = [0u8; 6];
    for (i, part) in s.split(':').enumerate() {
        mac[i] = u8::from_str_radix(part, 16)?;
    }
    Ok(mac)
}

fn read_secret_file(file: Option<&Path>, label: &str) -> Result<Option<String>, String> {
    let Some(path) = file else {
        return Ok(None);
    };
    let contents = std::fs::read_to_string(path)
        .map_err(|e| format!("failed to read {label} from {}: {e}", path.display()))?;
    let trimmed = contents.trim();
    if trimmed.is_empty() {
        return Err(format!("{label} file {} is empty", path.display()));
    }
    Ok(Some(trimmed.to_string()))
}

fn build_oauth_server(args: &Args) -> Result<Option<Arc<oauth::OAuthServer>>, String> {
    let client_secret = read_secret_file(
        args.oauth_client_secret_file.as_deref(),
        "OAUTH_CLIENT_SECRET_FILE",
    )?;
    let signing_key = read_secret_file(
        args.oauth_signing_key_file.as_deref(),
        "OAUTH_SIGNING_KEY_FILE",
    )?;

    match (&args.oauth_client_id, client_secret, signing_key) {
        (None, None, None) => Ok(None),
        (Some(client_id), Some(client_secret), Some(signing_key)) => {
            let mut redirect_uris = args.oauth_redirect_uri.clone();
            if let Some(project_id) = &args.google_project_id {
                if !project_id.is_empty() {
                    redirect_uris.extend(oauth::google_redirect_uris(project_id));
                }
            }
            if redirect_uris.is_empty() {
                warn!("OAuth client configured without --google-project-id or --oauth-redirect-uri; /oauth/authorize will reject all redirect URIs");
            }
            let server =
                oauth::OAuthServer::new(client_id.clone(), client_secret, signing_key, redirect_uris.clone())
                    .map_err(|e| e.to_string())?;
            info!(
                "Google Home OAuth 2.0 enabled ({} allowed redirect URI(s))",
                redirect_uris.len()
            );
            Ok(Some(Arc::new(server)))
        }
        _ => Err(
            "OAUTH_CLIENT_ID, OAUTH_CLIENT_SECRET_FILE, and OAUTH_SIGNING_KEY_FILE must all be set to enable Google Home OAuth 2.0"
                .to_string(),
        ),
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = Args::parse();

    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("INFO"))
        .format_timestamp(Some(env_logger::fmt::TimestampPrecision::Millis))
        .init();

    let tv: Box<dyn tv::TVConnection + Sync + Send> = if args.use_fake_tv {
        info!("Using in-memory fake TV");
        Box::new(tv::FakeTV::default())
    } else {
        let mac_str = args
            .lg_mac_addr
            .as_deref()
            .ok_or("--lg-mac-addr / LG_MAC_ADDR is required unless --use-fake-tv is set")?;
        let keycode = args
            .lg_keycode
            .as_deref()
            .ok_or("--lg-keycode / LG_KEYCODE is required unless --use-fake-tv is set")?;
        let tv_mac_addr = parse_mac(mac_str)?;
        Box::new(lgip::LGTV::new(args.lg_addr.clone(), tv_mac_addr, keycode))
    };

    let gamemode = match &args.gamemode_addr {
        Some(addr) => {
            let mac_str = args.server_mac_addr.as_deref().ok_or(
                "--server-mac-addr / SERVER_MAC_ADDR is required when --gamemode-addr is set",
            )?;
            let server_mac_addr = parse_mac(mac_str)?;
            info!("Host control enabled (addr={addr})");
            Some(Arc::new(GameModeController::new(
                addr.clone(),
                server_mac_addr,
            )))
        }
        None => None,
    };

    let app_state = AppState {
        fulfillment: FulfillmentHandler {
            tv: Arc::new(Mutex::new(tv)),
            volume_step_size: args.volume_step_size,
        },
        oauth: build_oauth_server(&args)?,
        gamemode,
    };

    server::run(&args.http_addr, app_state)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_path(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("cecvol-test-{name}-{nanos}"))
    }

    #[test]
    fn read_secret_file_handles_valid_empty_missing_none() {
        assert_eq!(read_secret_file(None, "TEST").unwrap(), None);

        let good = temp_path("good");
        fs::write(&good, "  secret-value\n").unwrap();
        let got = read_secret_file(Some(&good), "TEST");
        let _ = fs::remove_file(&good);
        assert_eq!(got.unwrap(), Some("secret-value".to_string()));

        let empty = temp_path("empty");
        fs::write(&empty, "  \n").unwrap();
        let got = read_secret_file(Some(&empty), "TEST");
        let _ = fs::remove_file(&empty);
        assert!(got.is_err());

        let missing = temp_path("missing");
        assert!(read_secret_file(Some(&missing), "TEST").is_err());
    }

    #[test]
    fn cli_parses_secret_files_and_rejects_inline_flags() {
        let args = Args::try_parse_from([
            "cecvol",
            "--use-fake-tv",
            "--server-mac-addr",
            "00:11:22:33:44:55",
            "--oauth-client-id",
            "cid",
            "--oauth-client-secret-file",
            "/tmp/client-secret",
            "--oauth-signing-key-file",
            "/tmp/signing-key",
        ])
        .unwrap();
        assert_eq!(
            args.oauth_client_secret_file,
            Some(PathBuf::from("/tmp/client-secret"))
        );
        assert_eq!(
            args.oauth_signing_key_file,
            Some(PathBuf::from("/tmp/signing-key"))
        );

        let inline_secret = Args::try_parse_from([
            "cecvol",
            "--use-fake-tv",
            "--server-mac-addr",
            "00:11:22:33:44:55",
            "--oauth-client-secret",
            "direct",
        ]);
        assert!(inline_secret.is_err());
    }

    #[test]
    fn build_oauth_server_reads_secret_files() {
        let secret_file = temp_path("oauth-secret");
        let key_file = temp_path("oauth-key");
        fs::write(&secret_file, format!("{}\n", "s".repeat(40))).unwrap();
        fs::write(&key_file, format!("{}\n", "k".repeat(40))).unwrap();

        let args = Args::try_parse_from([
            "cecvol",
            "--use-fake-tv",
            "--server-mac-addr",
            "00:11:22:33:44:55",
            "--oauth-client-id",
            "google-home-cecvol",
            "--google-project-id",
            "proj",
            "--oauth-client-secret-file",
            secret_file.to_str().unwrap(),
            "--oauth-signing-key-file",
            key_file.to_str().unwrap(),
        ])
        .unwrap();
        let res = build_oauth_server(&args);
        let _ = fs::remove_file(&secret_file);
        let _ = fs::remove_file(&key_file);
        assert!(res.unwrap().is_some());
    }
}
