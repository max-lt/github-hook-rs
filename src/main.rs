mod script;

use actix_web::web::Bytes;
use actix_web::web::Data;
use actix_web::web::Path;
use actix_web::HttpRequest;
use actix_web::HttpResponse;
use actix_web::HttpServer;
use actix_web::Responder;
use sha2::digest::KeyInit;
use sha2::digest::Mac;

type HmacSha256 = hmac::Hmac<sha2::Sha256>;

/// String holder that never prints its value: the whole `Config` is logged
/// at debug level on startup, and webhook secrets must not end up in logs.
#[derive(serde::Deserialize, Clone)]
#[serde(transparent)]
pub struct Secret(String);

impl Secret {
    pub fn as_bytes(&self) -> &[u8] {
        self.0.as_bytes()
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("***")
    }
}

fn default_events() -> Vec<String> {
    vec!["push".to_string()]
}

#[derive(Debug, serde::Deserialize, Clone)]
pub struct Project {
    pub secret: Secret,
    pub script: String,
    pub branch: Option<String>,
    /// Values of `X-GitHub-Event` that run the script.
    #[serde(default = "default_events")]
    pub events: Vec<String>,
}

#[derive(Debug, serde::Deserialize, Clone)]
pub struct Config {
    pub repositories: std::collections::BTreeMap<String, Project>,
}

const VERSION: &str = env!("CARGO_PKG_VERSION");
const SIG_HEADER: &str = "x-hub-signature-256";

async fn not_found() -> impl Responder {
    HttpResponse::NotFound().body("Not Found")
}

#[actix_web::get("/github-hook/version")]
async fn get_version() -> &'static str {
    VERSION
}

#[actix_web::post("/github-hook/{project_id}")]
async fn github_hook(
    config: Data<Config>,
    project_id: Path<String>,
    req: HttpRequest,
    data: Bytes,
) -> impl Responder {
    let project_id = project_id.into_inner();

    let config = match config.repositories.get(&project_id) {
        Some(c) => c,
        None => {
            return HttpResponse::NotFound().body("Invalid project_id");
        }
    };

    log::debug!("Found config for project \"{project_id}\": {:#?}", config);

    // Verify signature
    {
        let gh_sig = match req.headers().get(SIG_HEADER) {
            Some(h) => h.to_str().unwrap(),
            None => {
                return HttpResponse::BadRequest().body("Missing x-hub-signature");
            }
        };

        log::debug!("Received signature: {gh_sig}");

        let hash: String = {
            let mut mac = HmacSha256::new_from_slice(config.secret.as_bytes()).unwrap();
            mac.update(data.as_ref());
            hex::encode(mac.finalize().into_bytes())
        };

        log::debug!("Computed hash: {hash}");

        if gh_sig != format!("sha256={}", hash) {
            return HttpResponse::BadRequest().body("Invalid x-hub-signature");
        }
    }

    let gh_event = match req.headers().get("x-github-event") {
        Some(h) => h.to_str().unwrap(),
        None => {
            return HttpResponse::BadRequest().body("Missing x-github-event");
        }
    };

    // A webhook sends every event to this URL; without the filter an issue
    // comment deploys.
    if !config.events.iter().any(|e| e == gh_event) {
        return HttpResponse::Ok().body("ok");
    }

    // Get JSON body
    let json: serde_json::Value = serde_json::from_slice(data.as_ref()).unwrap();
    log::trace!("JSON: {}", serde_json::to_string_pretty(&json).unwrap());

    /*
     * Note that the event body may vary depending on the event source (github builtin hooks / github actions hooks)
     * Github builtin hooks: https://docs.github.com/en/developers/webhooks-and-events/webhooks/webhook-events-and-payloads#push
     * Github actions hooks: { ref, event, repository, commit, head, workflow, requestID } (strings only)
     */
    let reference = json.get("ref").unwrap().as_str().unwrap();
    log::trace!("Ref: {:?}", reference);

    let branch = reference.split('/').next_back().unwrap();
    log::debug!("Branch: {:?}", branch);

    if let Some(ref expected_branch) = config.branch {
        if branch != expected_branch {
            return HttpResponse::Ok().body("ok");
        }
    }

    script::run_script(config.script.clone());

    HttpResponse::Ok().body("ok")
}

#[actix_web::main]
async fn main() -> std::io::Result<()> {
    if std::env::args().any(|a| a == "--version") {
        println!("v{}", VERSION);
        return Ok(());
    }

    if std::env::var("RUST_LOG").is_err() {
        std::env::set_var("RUST_LOG", "github_hook_rs=debug");
    }

    env_logger::init();

    let config_path = std::env::var("CONFIG").expect("Environment variable CONFIG is required");
    let config = std::fs::File::open(&config_path)
        .unwrap_or_else(|e| panic!("Could not open config file {config_path}: {e}"));
    let config: Config = serde_yml::from_reader(config)
        .unwrap_or_else(|e| panic!("Could not parse config file {config_path}: {e}"));

    log::debug!("Config: {:#?}", config);

    let server = HttpServer::new(move || {
        actix_web::App::new()
            .app_data(Data::new(config.clone()))
            .service(get_version)
            .service(github_hook)
            .default_service(actix_web::web::to(not_found))
    });

    // SOCKET_PATH takes precedence over PORT. Cloudflared (and any local reverse
    // proxy) can point at the Unix socket without exposing a TCP port.
    if let Ok(sock_path) = std::env::var("SOCKET_PATH") {
        use std::os::unix::fs::PermissionsExt;

        // Clean up a stale socket from a previous run (typical bind_uds prereq).
        let _ = std::fs::remove_file(&sock_path);

        log::info!("Starting server on Unix socket {sock_path}");
        let server = server.bind_uds(&sock_path)?;

        // 0660 + group sharing lets the proxy (e.g. cloudflared) connect while
        // keeping world access out.
        std::fs::set_permissions(&sock_path, std::fs::Permissions::from_mode(0o660))?;

        server.run().await
    } else {
        let port = std::env::var("PORT").unwrap_or_else(|_| "8080".to_string());
        let port = port.parse::<u16>().expect("PORT must be a number");

        log::info!("Starting server on port {port}");
        server.bind(("0.0.0.0", port))?.run().await
    }
}
