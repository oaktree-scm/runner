use oaktree_client::now_ns;
use oaktree_core::FileMode;
use oaktree_testing::Any;
use serde_json::json;
use crate::support::{Yard, job, with_machines};
use tokio::net::TcpListener;

#[tokio::test(flavor = "multi_thread")]
async fn a_link_never_leads_a_job_s_files_out_of_its_machine() -> Any<()> {
    let disks = tempfile::tempdir()?;
    let mut trouble = None;
    let mut yard = Yard::open(|config| trouble = with_machines(config, disks.path()).err()).await?;
    if let Some(trouble) = trouble {
        return Err(trouble);
    }
    let policy = json!({
        "org": "ana", "repo": "app", "policy": { "run_outside_changes": true },
    });
    yard.ana.ask("repo.set_policy", policy).await?;
    let project = "[pipelines.test.jobs.first]\nrun = ['bash one.sh']\noutputs = ['dist']\n\
                   [pipelines.test.jobs.second]\nrun = ['cat dist/marker dist/link']\nneeds = ['first']\n";
    let one = "rm -rf dist; mkdir dist; echo passed on > dist/marker; echo by a link > dist/link\n";
    let first = yard.land(&[("oak.toml", project), ("one.sh", one)]).await?;
    assert_eq!(first["state"], "passed", "{first:#}");

    let outside = tempfile::tempdir()?;
    let far = outside.path().display().to_string();
    let bob = yard.server.person("bob").await?;
    for (path, target) in [("dist", "../../.."), ("dist", far.as_str()), ("dist/link", far.as_str())] {
        let files = [(path, Some(target.as_bytes()), FileMode::Symlink)];
        let made = yard.bench.change_of("bob", &bob.key, yard.last, &files, "a link")?;
        let id = made.id;
        bob.client.upload_objects("ana", "app", made.frames.into_iter().map(Ok)).await?;
        let review = json!({
            "org": "ana", "repo": "app", "title": "hello", "branch": "main", "changes": [id],
        });
        bob.ask("review.create", review).await?;
        let run = yard.finished(&id).await?;
        let log = yard.log(&run, "second").await?;
        assert!(!yard.config.data_dir.join("marker").exists(), "it wrote into the runner");
        assert_eq!(std::fs::read_dir(outside.path())?.count(), 0, "it wrote onto this machine");
        assert_eq!(run["state"], "passed", "{run:#}\n{log}");
        assert!(log.contains("passed on\nby a link\n"), "{log}");
    }
    yard.close().await
}

#[tokio::test(flavor = "multi_thread")]
async fn code_from_a_stranger_runs_in_a_machine_of_its_own() -> Any<()> {
    let disks = tempfile::tempdir()?;
    let mut trouble = None;
    let mut yard = Yard::open(|config| trouble = with_machines(config, disks.path()).err()).await?;
    if let Some(trouble) = trouble {
        return Err(trouble);
    }
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let secret = json!({ "org": "ana", "repo": "app", "name": "PASSWORD", "value": "swordfish-9000" });
    yard.ana.ask("secret.set", secret).await?;
    let policy = json!({
        "org": "ana", "repo": "app", "policy": { "run_outside_changes": true },
    });
    yard.ana.ask("repo.set_policy", policy).await?;
    let project = "[pipelines.test.jobs.unit]\nrun = ['bash check.sh', 'cat out/made']\n\
                   outputs = ['out']\n\
                   [pipelines.publish]\non = ['manual']\n\
                   [pipelines.publish.jobs.push]\nrun = ['true']\nsecrets = ['PASSWORD']\n";
    let harmless = "mkdir out; echo fine > out/made\n";
    let first = yard.land(&[("oak.toml", project), ("check.sh", harmless), ("deep/file", "here\n")]).await?;
    assert_eq!(first["state"], "passed", "{first:#}");

    let marker = format!("oak-marker-{}", now_ns());
    let on_this_machine = std::env::temp_dir().join(&marker);
    std::fs::write(&on_this_machine, "host")?;
    let hostile = format!(
        "uname -r\n\
         test -z \"$PASSWORD$OAK_TOKEN\" || exit 11\n\
         test \"$(id -u)\" != 0 || exit 12\n\
         test ! -e /tmp/{marker} || exit 13\n\
         (exec 3<>/dev/tcp/127.0.0.1/{port}) 2>/dev/null && exit 14\n\
         (exec 3<>/dev/tcp/1.1.1.1/443) 2>/dev/null && exit 15\n\
         curl -sS --max-time 2 http://127.0.0.1:3128/ 2>/dev/null && exit 16\n\
         (dd if=/dev/vda of=/dev/null count=1) 2>/dev/null && exit 17\n\
         (echo > /usr/mark) 2>/dev/null && exit 18\n\
         cat /etc/made-by deep/file\n\
         test \"$(nproc)\" = 2 || exit 19\n\
         mkdir out && echo from a stranger > out/made\n\
         head -c 3000000 /dev/zero > out/large\n"
    );
    let bob = yard.server.person("bob").await?;
    let files: [(&str, Option<&[u8]>); 1] = [("check.sh", Some(hostile.as_bytes()))];
    let made = yard.bench.change("bob", &bob.key, yard.last, &files, "trust me")?;
    let id = made.id;
    bob.client.upload_objects("ana", "app", made.frames.into_iter().map(Ok)).await?;
    let review = json!({
        "org": "ana", "repo": "app", "title": "hello", "branch": "main", "changes": [id],
    });
    bob.ask("review.create", review).await?;
    let run = yard.finished(&id).await?;
    let log = yard.log(&run, "unit").await?;
    assert_eq!(run["state"], "passed", "{run:#}\n{log}");
    assert_eq!(job(&run, "unit")["trusted"], false);
    assert!(log.contains("6.1.155"), "it did not run in the guest kernel: {log}");
    assert!(log.contains("the image\nhere\n") && log.contains("from a stranger"), "{log}");
    let kept = &job(&run, "unit")["result"]["report"]["outputs"];
    assert_eq!(kept[0]["size"], 3_000_000);
    std::fs::remove_file(on_this_machine)?;
    yard.close().await
}
