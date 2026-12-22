//! 設定を読んで確かめるだけ。起動前の確認に使う。
//!
//! ファイルそのものを対象にする命令なので、`--config` はここに残る
//! (DR-0028 決定 6)。

use std::path::Path;
use std::process::ExitCode;

use llm_gateway::Config;
use llm_gateway::config::{NsAuth, jwt};
use llm_gateway::credential::file::FileStore;
use llm_gateway::credential::{CredentialId, Persistence};

use crate::failure::Failure;
use crate::load;

pub fn run(config_path: &Path) -> Result<ExitCode, Failure> {
    let config = load(config_path)?;
    let dir = config.store.resolve_dir();

    println!("config       {}", config_path.display());
    println!("listen       {}", listen_line(&config.server));
    if let Some(binary) = &config.server.binary_path {
        println!("binary       {}", binary.display());
    }
    println!("store        {}", dir.display());
    println!("credentials  {}", config.credentials.len());
    println!("namespaces   {}", config.namespace_names().join(", "));
    for line in namespace_summary_lines(&config) {
        println!("{line}");
    }
    let (destinations, _) = config.webhook.destinations();
    println!(
        "webhook      {}",
        match destinations.len() {
            0 => "not configured".to_owned(),
            1 => destinations[0].to_string(),
            count => format!("{count} endpoints"),
        }
    );

    // 認証情報が置かれているかは、起動しないと分からない部分。ここで見ておくと
    // 動かしてから 401 で気づく事態を減らせる。
    let store = FileStore::open(&dir).map_err(|e| Failure::from(e.to_string()))?;
    let placed = store.list().unwrap_or_default();

    let mut missing = Vec::new();
    let mut unreadable = Vec::new();
    for name in config.credentials.keys() {
        let id = CredentialId::new(name.as_str());
        match store.load(&id) {
            Ok(_) => {}
            // ファイルはあるのに読めない場合を「ありません」と言うと、
            // 置き直しても直らない原因を探すことになる。
            Err(e) if placed.contains(&id) => unreadable.push((name.as_str(), e.to_string())),
            Err(_) => missing.push(name.as_str()),
        }
    }

    // 走らせる実行ファイルは登録簿へ焼き込まれる (DR-0028 決定 2)。無い道を
    // 焼き込むと、監督者が上げようとした時点で初めて分かる。
    if let Some(binary) = &config.server.binary_path
        && !binary.exists()
    {
        println!("\nwarning: the binary written in [server] binary_path is not there:");
        println!("  {}", binary.display());
    }

    let orphans = orphaned_automatic_keys(&config);
    if !orphans.is_empty() {
        println!(
            "\nwarning: these automatic keys belong to no jwt namespace of this configuration:"
        );
        for path in &orphans {
            println!("  {}", path.display());
        }
        println!(
            "  they hold private keys, and a jwt namespace of the same name would accept them again;"
        );
        println!("  delete them (and their .lock) once the namespace is gone for every unit");
    }

    let unrouted = config.namespaces_without_routing();
    if !unrouted.is_empty() {
        println!("\nwarning: these namespaces have no routing rule, so every model falls back");
        println!("to the declared order of credentials:");
        for name in &unrouted {
            println!("  {name}");
        }
        println!("  write `[[ns.<name>.routing]]` to say which route each model takes");
    }

    let unaliased = config.namespaces_without_aliases();
    if !unaliased.is_empty() {
        println!("\nwarning: these namespaces write no short name of their own:");
        for name in &unaliased {
            println!("  {name}");
        }
        println!("  write `[ns.<name>.aliases]` to add short names of your own");
    }

    let unpointed = config.status_sources_without_routes();
    if !unpointed.is_empty() {
        println!("\nwarning: no route names these status sources, so they describe nothing:");
        for name in &unpointed {
            println!("  {name}");
        }
        println!("  write `status_source = \"<name>\"` on the routes each source speaks for");
    }

    let unpriced = config.keepalive_horizon_without_pricing(&|model| {
        llm_gateway::config::KeepaliveHorizon::breakeven(
            llm_gateway::preset::pricing::for_model(model).as_ref(),
        )
        .is_some()
    });
    if !unpriced.is_empty() {
        println!(
            "\nwarning: no 1-hour cache write or cache read price is known for these models, so a keepalive horizon"
        );
        println!("written as a share of the break-even time falls back to the default:");
        for (ns_name, model) in &unpriced {
            println!("  {ns_name}: {model}");
        }
    }

    // 単価表は手で書くので、新しいモデルが出ると置いていかれる。動かす前に
    // 見えるのは設定に名前を書いた分だけ (upstream に聞いた一覧は起動しないと
    // 無い) なので、ここで挙がらなくても discovery 側がもう一度見る。
    let gaps = llm_gateway::preset::pricing::gaps(config.declared_model_names());
    if !gaps.is_empty() {
        println!("\nwarning: the price table does not describe these models:");
        for gap in &gaps {
            println!("  {gap}");
        }
        println!("  add a row to `preset/pricing.rs` so the cost is not guessed");
    }

    if missing.is_empty() && unreadable.is_empty() {
        println!("\nno problems found");
        return Ok(ExitCode::SUCCESS);
    }

    if !missing.is_empty() {
        println!("\nthese credentials are not in {}:", dir.display());
        for name in &missing {
            println!("  {name}.json");
        }
        println!("  `llm-gateway login --type <type> <name>` obtains them");
    }
    if !unreadable.is_empty() {
        println!("\nthese credentials could not be read:");
        for (name, reason) in &unreadable {
            println!("  {name}: {reason}");
        }
    }
    Ok(ExitCode::FAILURE)
}

/// 設定に `jwt` の namespace として無い名前の自動の鍵のファイル (DR-0037 §12)。
///
/// ns を消した・改名した後も秘密鍵は state に残り、同じ名前の ns を書くとその鍵が
/// また効く。daemon には消させず (別の設定の unit が使っているかもしれない)、人に
/// 知らせる。
fn orphaned_automatic_keys(config: &Config) -> Vec<std::path::PathBuf> {
    let Some(dir) = config.auto_keys_path("_").parent().map(Path::to_path_buf) else {
        return Vec::new();
    };
    let mut orphans: Vec<std::path::PathBuf> = std::fs::read_dir(&dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            let ns = name.strip_suffix(".jwks.jsonl")?;
            let wanted = config
                .namespace(ns)
                .is_some_and(|n| matches!(n.auth, NsAuth::Jwt(_)));
            (!wanted).then(|| entry.path())
        })
        .collect();
    orphans.sort();
    orphans
}

/// namespace ごとの要約行。
///
/// 名前を並べるだけでは、節が丸ごと消えていても「居る」ようにしか見えない。
/// 数を並べると、0 が並んだ行がその場で目に入る。`jwt` の namespace には、
/// 指している鍵束と中の kid を続けて出す (秘密鍵は出さない)。
fn namespace_summary_lines(config: &Config) -> Vec<String> {
    let mut lines = Vec::new();
    for (name, ns) in &config.namespaces {
        lines.push(format!(
            "  {name:<11}{} routing, {} aliases, {} cache",
            ns.routing.len(),
            ns.aliases.len(),
            ns.cache.len()
        ));
        if let NsAuth::Jwt(jwt) = &ns.auth {
            if let Some(path) = jwt.ring.path() {
                lines.push(format!("  {:<11}keys_file {}", "", path.display()));
            }
            lines.push(format!("  {:<11}kids {}", "", jwt.ring.kids().join(", ")));
            // gateway が入れ替える鍵の置き場と周期 (DR-0037)。daemon の外では警告が
            // 見えないので、まだ無いのか読めないのかをここで言い分ける。
            let auto_path = config.auto_keys_path(name);
            let every = llm_gateway::config::format_duration_secs(jwt.key_rotation_secs);
            match jwt::auto::kids(&auto_path) {
                Ok(Some(kids)) if !kids.is_empty() => {
                    lines.push(format!(
                        "  {:<11}automatic keys {} (every {every})",
                        "",
                        auto_path.display()
                    ));
                    lines.push(format!("  {:<11}automatic kids {}", "", kids.join(", ")));
                }
                Ok(_) => lines.push(format!(
                    "  {:<11}automatic keys {} (every {every}, none yet; a running unit makes one)",
                    "",
                    auto_path.display()
                )),
                Err(e) => lines.push(format!(
                    "  {:<11}automatic keys {}: cannot read ({e})",
                    "",
                    auto_path.display()
                )),
            }
        }
    }
    lines
}

/// 待ち受け行。
///
/// 待ち受けない設定でも住所は出す。問い合わせ先はこの値で組むので、伏せると
/// 「どこへ聞きに行くのか」が見えなくなる。
fn listen_line(server: &llm_gateway::config::Server) -> String {
    if server.disabled {
        return format!(
            "{} (disabled: this configuration does not listen)",
            server.listen
        );
    }
    server.listen.clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 待ち受けない設定でも `check` は通る。無効だとは明示する。
    #[test]
    fn checking_a_disabled_config_succeeds_and_says_so() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("dummy.toml");
        // 認証情報の置き場は試験用の空ディレクトリにする (実運用を触らない)。
        std::fs::write(
            &path,
            format!(
                "[server]\ndisabled = true\nlisten = \"127.0.0.1:11300\"\n\n\
                 [store]\ntype = \"file\"\ndir = \"{}\"\n",
                dir.path().join("creds").display()
            ),
        )
        .unwrap();

        assert_eq!(run(&path).unwrap(), ExitCode::SUCCESS);
    }

    /// 実行ファイルの指定も読める (登録簿へ焼き込まれる値なので、ここで見える)。
    #[test]
    fn a_binary_path_is_read_and_shown() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("dummy.toml");
        std::fs::write(
            &path,
            format!(
                "[server]\nlisten = \"127.0.0.1:11300\"\nbinary_path = \"/opt/homebrew/bin/llm-gateway\"\n\n\
                 [store]\ntype = \"file\"\ndir = \"{}\"\n",
                dir.path().join("creds").display()
            ),
        )
        .unwrap();

        let config = load(&path).unwrap();
        assert_eq!(
            config.server.binary_path,
            Some(std::path::PathBuf::from("/opt/homebrew/bin/llm-gateway"))
        );
        assert_eq!(run(&path).unwrap(), ExitCode::SUCCESS);
    }

    /// 要約行は namespace ごとに 1 行、数がそのまま並ぶ。
    #[test]
    fn the_summary_line_counts_what_each_namespace_wrote() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("dummy.toml");
        std::fs::write(
            &path,
            r#"
[credentials.a]
type = "claude_oauth"

[routes.a]
provider = "anthropic"
credential = "a"

[ns.personal]

[ns.work]
aliases = { fast = "claude-haiku-*" }

[[ns.work.routing]]
models = ["*"]
routes = ["a"]

[[ns.work.cache]]
models = ["*"]
main = "keepalive"
"#,
        )
        .unwrap();
        let config = load(&path).unwrap();

        assert_eq!(
            namespace_summary_lines(&config),
            vec![
                "  personal   0 routing, 0 aliases, 0 cache".to_owned(),
                "  work       1 routing, 1 aliases, 1 cache".to_owned(),
            ]
        );
    }

    /// `jwt` の namespace は、鍵束のパスと kid を要約行の下に出す。秘密鍵は出さない。
    #[test]
    fn a_jwt_namespace_shows_its_key_ring() {
        let dir = tempfile::TempDir::new().unwrap();
        let ring = dir.path().join("claude.jwks.jsonl");
        let jwk = |kid: &str, seed: u8| {
            llm_gateway::config::jwt::private_jwk(
                kid,
                &llm_gateway::config::jwt::signing_key(&[seed; 32]),
            )
        };
        std::fs::write(&ring, format!("{}\n{}\n", jwk("mbp", 1), jwk("mini", 2))).unwrap();
        let path = dir.path().join("dummy.toml");
        std::fs::write(
            &path,
            format!(
                "[stats]\ndir = \"{}\"\n[ns.claude]\nauth = \"jwt\"\nmax_ttl = \"1d\"\nkeys_file = \"{}\"\n",
                dir.path().display(),
                ring.display()
            ),
        )
        .unwrap();
        let automatic = dir.path().join("jwt-keys/claude.jwks.jsonl");
        let lines = namespace_summary_lines(&load(&path).unwrap());
        assert_eq!(
            lines,
            vec![
                "  claude     0 routing, 0 aliases, 0 cache".to_owned(),
                format!("             keys_file {}", ring.display()),
                "             kids mbp, mini".to_owned(),
                format!(
                    "             automatic keys {} (every 7d, none yet; a running unit makes one)",
                    automatic.display()
                ),
            ]
        );
        std::fs::create_dir_all(automatic.parent().unwrap()).unwrap();
        std::fs::write(
            &automatic,
            format!("{}\n", jwk("claude-2026-10-06-0a0b", 3)),
        )
        .unwrap();
        let lines = namespace_summary_lines(&load(&path).unwrap());
        assert_eq!(
            lines.last().unwrap(),
            "             automatic kids claude-2026-10-06-0a0b"
        );
        let secret = jwk("mbp", 1)["d"].as_str().unwrap().to_owned();
        assert!(!lines.concat().contains(&secret));

        // 壊れた自動の鍵束は「まだ無い」と区別して、読めない理由を出す (秘密は出さない)。
        let mut mixed = jwk("claude-2026-10-06-0c0d", 4);
        let hidden = mixed["d"].as_str().unwrap().to_owned();
        mixed["x"] = jwk("other", 5)["x"].clone();
        std::fs::write(&automatic, format!("{mixed}\n")).unwrap();
        let lines = namespace_summary_lines(&load(&path).unwrap());
        let last = lines.last().unwrap();
        assert!(
            last.starts_with(&format!(
                "             automatic keys {}: cannot read (line 1",
                automatic.display()
            )),
            "{last}"
        );
        assert!(!lines.concat().contains(&hidden), "{last}");

        // 入れ替えが退避して作り直した後は、読めない表示が消える。
        let reserved = std::collections::BTreeSet::new();
        let rotation = jwt::auto::Rotation {
            ns: "claude",
            path: &automatic,
            every: 7 * 86_400,
            max_token_ttl: 86_400,
            reserved: &reserved,
        };
        let outcome =
            jwt::auto::rotate(&rotation, 1_791_270_000, &mut |b: &mut [u8]| b.fill(6)).unwrap();
        assert!(outcome.broken.is_some());
        let lines = namespace_summary_lines(&load(&path).unwrap());
        assert_eq!(
            lines.last().unwrap(),
            &format!("             automatic kids {}", outcome.created.unwrap())
        );
    }

    /// 設定に `jwt` の namespace として無い名前の自動の鍵のファイルを挙げる (ns を消した・
    /// 改名した後に秘密鍵が残っている)。入れ替えが退避した `.broken.<日時>` は挙げない。
    #[test]
    fn automatic_keys_of_namespaces_not_in_the_configuration_are_listed() {
        let dir = tempfile::tempdir().unwrap();
        let ring = dir.path().join("lab.jwks.jsonl");
        std::fs::write(
            &ring,
            llm_gateway::config::jwt::private_jwk(
                "k",
                &llm_gateway::config::jwt::signing_key(&[1; 32]),
            )
            .to_string(),
        )
        .unwrap();
        let path = dir.path().join("c.toml");
        std::fs::write(
            &path,
            format!(
                "[stats]\ndir = \"{}\"\n[ns.lab]\nauth = \"jwt\"\nmax_ttl = \"1d\"\nkeys_file = \"{}\"\n[ns.open]\n",
                dir.path().join("stats").display(),
                ring.display()
            ),
        )
        .unwrap();
        let config = load(&path).unwrap();
        assert!(
            orphaned_automatic_keys(&config).is_empty(),
            "no directory yet"
        );
        let keys = dir.path().join("stats/jwt-keys");
        std::fs::create_dir_all(&keys).unwrap();
        for name in [
            "lab.jwks.jsonl",
            "lab.jwks.jsonl.lock",
            "gone.jwks.jsonl",
            "gone.jwks.jsonl.lock",
            "open.jwks.jsonl",
            "lab.jwks.jsonl.tmp.1.2",
            "lab.jwks.jsonl.broken.20261006T070000Z",
            "gone.jwks.jsonl.broken.20261006T070000Z.1",
        ] {
            std::fs::write(keys.join(name), "").unwrap();
        }
        assert_eq!(
            orphaned_automatic_keys(&config),
            vec![keys.join("gone.jwks.jsonl"), keys.join("open.jwks.jsonl")]
        );
    }

    /// 待ち受け行は、無効かどうかで書き分ける。住所そのものは伏せない。
    #[test]
    fn the_listen_line_says_when_it_does_not_listen() {
        use llm_gateway::config::Server;

        let listening = Server {
            listen: "127.0.0.1:11300".to_owned(),
            ..Server::default()
        };
        assert_eq!(listen_line(&listening), "127.0.0.1:11300");

        let quiet = Server {
            disabled: true,
            ..listening
        };
        let line = listen_line(&quiet);
        assert!(
            line.contains("127.0.0.1:11300"),
            "the endpoint is visible: {line}"
        );
        assert!(line.contains("disabled"), "{line}");
    }
}
