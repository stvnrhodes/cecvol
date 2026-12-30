use crate::wol;
use log::{error, info, warn};
use serde::{Deserialize, Serialize};
use std::io::ErrorKind;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

const STATUS_TIMEOUT: Duration = Duration::from_secs(3);
const ACTION_TIMEOUT: Duration = Duration::from_secs(15);
const WOL_POLL_INTERVAL: Duration = Duration::from_secs(2);
const WOL_POLL_MAX_DURATION: Duration = Duration::from_secs(60);

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct GameModeStatus {
    pub reachable: bool,
    pub gamemode: bool,
    pub waking: bool,
}

#[derive(Deserialize)]
struct RemoteStatus {
    gamemode: bool,
}

#[derive(Debug)]
enum RemoteError {
    Unreachable(String),
    Other(String),
}

impl std::fmt::Display for RemoteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RemoteError::Unreachable(s) | RemoteError::Other(s) => write!(f, "{s}"),
        }
    }
}

fn classify_ureq_error(method: &str, path: &str, err: ureq::Error) -> RemoteError {
    let msg = format!("{method} {path} failed: {err}");
    match err {
        ureq::Error::HostNotFound
        | ureq::Error::ConnectionFailed
        | ureq::Error::Timeout(ureq::Timeout::Connect)
        | ureq::Error::Timeout(ureq::Timeout::Resolve) => RemoteError::Unreachable(msg),
        ureq::Error::Io(io_err)
            if matches!(
                io_err.kind(),
                ErrorKind::ConnectionRefused
                    | ErrorKind::HostUnreachable
                    | ErrorKind::NetworkUnreachable
            ) =>
        {
            RemoteError::Unreachable(msg)
        }
        _ => RemoteError::Other(msg),
    }
}

#[derive(Clone)]
pub struct GameModeController {
    addr: Arc<str>,
    mac_addr: [u8; 6],
    status_agent: ureq::Agent,
    action_agent: ureq::Agent,
    waking: Arc<AtomicBool>,
}

impl GameModeController {
    pub fn new(addr: String, mac_addr: [u8; 6]) -> Self {
        Self::with_timeouts(addr, mac_addr, STATUS_TIMEOUT, ACTION_TIMEOUT)
    }

    fn with_timeouts(
        addr: String,
        mac_addr: [u8; 6],
        status_timeout: Duration,
        action_timeout: Duration,
    ) -> Self {
        let status_agent = ureq::Agent::config_builder()
            .timeout_resolve(Some(status_timeout))
            .timeout_connect(Some(status_timeout))
            .timeout_global(Some(status_timeout))
            .max_idle_connections(0)
            .max_idle_connections_per_host(0)
            .http_status_as_error(false)
            .build()
            .into();
        let action_agent = ureq::Agent::config_builder()
            .timeout_resolve(Some(status_timeout))
            .timeout_connect(Some(status_timeout))
            .timeout_global(Some(action_timeout))
            .max_idle_connections(0)
            .max_idle_connections_per_host(0)
            .http_status_as_error(false)
            .build()
            .into();
        Self {
            addr: Arc::from(addr),
            mac_addr,
            status_agent,
            action_agent,
            waking: Arc::new(AtomicBool::new(false)),
        }
    }

    fn unreachable_status(&self) -> GameModeStatus {
        GameModeStatus {
            reachable: false,
            gamemode: false,
            waking: self.waking.load(Ordering::SeqCst),
        }
    }

    fn status_from_remote(&self, remote: RemoteStatus) -> GameModeStatus {
        GameModeStatus {
            reachable: true,
            gamemode: remote.gamemode,
            waking: self.waking.load(Ordering::SeqCst),
        }
    }

    fn request(&self, agent: &ureq::Agent, method: &str, path: &str) -> Result<String, RemoteError> {
        let url = format!("http://{}{path}", self.addr);
        let res = match method {
            "GET" => agent.get(&url).call(),
            "POST" => agent.post(&url).send_empty(),
            _ => return Err(RemoteError::Other(format!("unsupported method: {method}"))),
        };
        let mut resp = res.map_err(|e| classify_ureq_error(method, path, e))?;
        let code = resp.status().as_u16();
        let body = resp
            .body_mut()
            .read_to_string()
            .map_err(|e| RemoteError::Other(format!("failed to read {path} response: {e}")))?;
        if !(200..300).contains(&code) {
            return Err(RemoteError::Other(format!(
                "{method} {path} returned HTTP {code}: {body}"
            )));
        }
        Ok(body)
    }

    fn request_status(
        &self,
        agent: &ureq::Agent,
        method: &str,
        path: &str,
    ) -> Result<RemoteStatus, RemoteError> {
        let body = self.request(agent, method, path)?;
        serde_json::from_str(&body)
            .map_err(|e| RemoteError::Other(format!("failed to parse {path} JSON: {e}")))
    }

    pub fn status(&self) -> GameModeStatus {
        match self.request_status(&self.status_agent, "GET", "/status") {
            Ok(remote) => self.status_from_remote(remote),
            Err(RemoteError::Unreachable(_)) => self.unreachable_status(),
            Err(e) => {
                warn!("Host status check failed: {e}");
                self.unreachable_status()
            }
        }
    }

    pub fn set_gamemode(&self, enabled: bool) -> Result<GameModeStatus, String> {
        if enabled {
            match self.request_status(&self.action_agent, "POST", "/gamemode/start") {
                Ok(remote) => {
                    self.waking.store(false, Ordering::SeqCst);
                    info!("Started Game Mode");
                    return Ok(self.status_from_remote(remote));
                }
                Err(RemoteError::Unreachable(e)) => {
                    warn!("Host unreachable ({e}); sending WoL and waiting to start Game Mode");
                    if let Err(wol_err) = wol::wake(self.mac_addr) {
                        error!("Failed to send WoL packet: {wol_err}");
                        return Err(format!("host unreachable and WoL failed: {wol_err}"));
                    }
                    self.spawn_wol_start_task();
                    return Ok(self.unreachable_status());
                }
                Err(e) => return Err(e.to_string()),
            }
        }

        self.waking.store(false, Ordering::SeqCst);
        let remote = self
            .request_status(&self.action_agent, "POST", "/gamemode/stop")
            .map_err(|e| e.to_string())?;
        info!("Stopped Game Mode");
        Ok(self.status_from_remote(remote))
    }

    pub fn wake(&self) -> Result<(), String> {
        wol::wake(self.mac_addr).map_err(|e| format!("WoL failed: {e}"))?;
        info!("Sent Wake-on-LAN packet");
        Ok(())
    }

    pub fn sleep(&self) -> Result<(), String> {
        self.waking.store(false, Ordering::SeqCst);
        self.request(&self.action_agent, "POST", "/suspend")
            .map(|_| {
                info!("Requested host suspend");
            })
            .map_err(|e| e.to_string())
    }

    fn spawn_wol_start_task(&self) {
        if self
            .waking
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return;
        }
        let ctrl = self.clone();
        thread::spawn(move || {
            let deadline = Instant::now() + WOL_POLL_MAX_DURATION;
            while ctrl.waking.load(Ordering::SeqCst) && Instant::now() < deadline {
                thread::sleep(WOL_POLL_INTERVAL);
                if !ctrl.waking.load(Ordering::SeqCst) {
                    break;
                }
                if ctrl
                    .request_status(&ctrl.status_agent, "GET", "/status")
                    .is_ok()
                {
                    if !ctrl.waking.load(Ordering::SeqCst) {
                        break;
                    }
                    match ctrl.request_status(&ctrl.action_agent, "POST", "/gamemode/start") {
                        Ok(_) => info!("Started Game Mode after WoL"),
                        Err(err) => error!("POST /gamemode/start after WoL failed: {err}"),
                    }
                    break;
                }
            }
            ctrl.waking.store(false, Ordering::SeqCst);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::Mutex;

    struct MockServer {
        addr: String,
        requests: Arc<Mutex<Vec<String>>>,
        gamemode: Arc<AtomicBool>,
        stop_flag: Arc<AtomicBool>,
    }

    impl MockServer {
        fn start(initial_gamemode: bool, fail_start: bool, start_delay: Duration) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap().to_string();
            let requests = Arc::new(Mutex::new(Vec::new()));
            let gamemode = Arc::new(AtomicBool::new(initial_gamemode));
            let stop_flag = Arc::new(AtomicBool::new(false));

            let reqs_c = requests.clone();
            let gm_c = gamemode.clone();
            let stop_c = stop_flag.clone();
            thread::spawn(move || {
                for stream in listener.incoming() {
                    if stop_c.load(Ordering::SeqCst) {
                        break;
                    }
                    let Ok(mut stream) = stream else { break };
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut first_line = String::new();
                    if reader.read_line(&mut first_line).unwrap_or(0) == 0 {
                        continue;
                    }
                    loop {
                        let mut line = String::new();
                        let n = reader.read_line(&mut line).unwrap_or(0);
                        if n == 0 || line == "\r\n" || line == "\n" {
                            break;
                        }
                    }
                    let req_line = first_line.trim().to_string();
                    reqs_c.lock().unwrap().push(req_line.clone());

                    let status_json = |gm: bool| format!(r#"{{"gamemode":{gm}}}"#);

                    let (code, body) = if req_line.starts_with("GET /status ") {
                        (200, status_json(gm_c.load(Ordering::SeqCst)))
                    } else if req_line.starts_with("POST /gamemode/start ") {
                        if !start_delay.is_zero() {
                            thread::sleep(start_delay);
                        }
                        if fail_start {
                            (500, r#"{"error":"systemctl_failed"}"#.to_string())
                        } else {
                            gm_c.store(true, Ordering::SeqCst);
                            (200, status_json(true))
                        }
                    } else if req_line.starts_with("POST /gamemode/stop ") {
                        gm_c.store(false, Ordering::SeqCst);
                        (200, status_json(false))
                    } else if req_line.starts_with("POST /suspend ") {
                        (200, r#"{"ok":true}"#.to_string())
                    } else {
                        (404, r#"{"error":"not found"}"#.to_string())
                    };

                    let resp = format!(
                        "HTTP/1.1 {code} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes());
                }
            });

            Self {
                addr,
                requests,
                gamemode,
                stop_flag,
            }
        }
    }

    impl Drop for MockServer {
        fn drop(&mut self) {
            self.stop_flag.store(true, Ordering::SeqCst);
            let _ = TcpStream::connect(&self.addr);
        }
    }

    #[test]
    fn status_parses_reachable_and_handles_unreachable() {
        let srv = MockServer::start(true, false, Duration::ZERO);
        let ctrl = GameModeController::new(srv.addr.clone(), [0; 6]);
        let st = ctrl.status();
        assert!(st.reachable);
        assert!(st.gamemode);
        assert!(!st.waking);

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let closed_addr = listener.local_addr().unwrap().to_string();
        drop(listener);
        let bad_ctrl = GameModeController::new(closed_addr, [0; 6]);
        let bad_st = bad_ctrl.status();
        assert!(!bad_st.reachable);
        assert!(!bad_st.gamemode);
    }

    #[test]
    fn set_gamemode_start_stop_and_http_error() {
        let srv = MockServer::start(false, false, Duration::ZERO);
        let ctrl = GameModeController::new(srv.addr.clone(), [0; 6]);

        let st = ctrl.set_gamemode(true).unwrap();
        assert!(st.reachable && st.gamemode);
        assert!(srv.gamemode.load(Ordering::SeqCst));

        let st = ctrl.set_gamemode(false).unwrap();
        assert!(st.reachable && !st.gamemode);
        assert!(!srv.gamemode.load(Ordering::SeqCst));

        let err_srv = MockServer::start(false, true, Duration::ZERO);
        let err_ctrl = GameModeController::new(err_srv.addr.clone(), [0; 6]);
        let err = err_ctrl.set_gamemode(true).unwrap_err();
        assert!(err.contains("HTTP 500"));
        assert!(!err_ctrl.status().waking);
    }

    #[test]
    fn slow_start_timeout_does_not_trigger_waking() {
        let srv = MockServer::start(false, false, Duration::from_millis(250));
        let ctrl = GameModeController::with_timeouts(
            srv.addr.clone(),
            [0; 6],
            Duration::from_millis(100),
            Duration::from_millis(80),
        );
        let err = ctrl.set_gamemode(true).unwrap_err();
        assert!(!err.is_empty());
        assert!(!ctrl.waking.load(Ordering::SeqCst));
    }

    #[test]
    fn classify_ureq_error_distinguishes_connect_vs_global_timeout() {
        assert!(matches!(
            classify_ureq_error(
                "POST",
                "/gamemode/start",
                ureq::Error::Timeout(ureq::Timeout::Connect),
            ),
            RemoteError::Unreachable(_)
        ));
        assert!(matches!(
            classify_ureq_error(
                "POST",
                "/gamemode/start",
                ureq::Error::Timeout(ureq::Timeout::Global),
            ),
            RemoteError::Other(_)
        ));
    }

    #[test]
    fn sleep_calls_suspend_endpoint_and_clears_waking() {
        let srv = MockServer::start(true, false, Duration::ZERO);
        let ctrl = GameModeController::new(srv.addr.clone(), [0; 6]);
        ctrl.waking.store(true, Ordering::SeqCst);
        ctrl.sleep().unwrap();
        assert!(!ctrl.waking.load(Ordering::SeqCst));
        assert!(srv
            .requests
            .lock()
            .unwrap()
            .iter()
            .any(|r| r.starts_with("POST /suspend ")));
    }
}
