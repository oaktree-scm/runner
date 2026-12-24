use oaktree_testing::Any;
use oaktree_crypto::ObjectId;
use serde_json::{Value, json};
use std::time::{Duration, Instant};
use crate::support::{Yard, job};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

#[tokio::test(flavor = "multi_thread")]
async fn a_failing_test_fails_the_pipeline_and_its_fix_passes() -> Any<()> {
    let mut yard = Yard::open(|_| {}).await?;
    let project = "[pipelines.test.jobs.unit]\nrun = ['echo checking', 'sh check.sh']\n";
    let check = "test \"$(cat answer)\" = 42 || { echo \"wrong: $(cat answer)\"; exit 3; }\n";
    let bad = yard.land(&[("oak.toml", project), ("check.sh", check), ("answer", "41\n")]).await?;
    assert_eq!(bad["state"], "failed");
    let unit = job(&bad, "unit");
    assert_eq!(unit["result"]["report"]["exit_code"], 3);
    assert_eq!(unit["reason"], "it ended with exit code 3");
    let log = yard.log(&bad, "unit").await?;
    assert_eq!(log, "$ echo checking\nchecking\n$ sh check.sh\nwrong: 41\n");

    let good = yard.land(&[("answer", "42\n")]).await?;
    assert_eq!(good["state"], "passed", "{good:#}");
    assert!(job(&good, "unit")["result"]["report"]["highest_memory_mb"].as_u64() > Some(0));
    yard.close().await
}

#[tokio::test(flavor = "multi_thread")]
async fn a_job_sees_its_files_and_nothing_of_this_machine() -> Any<()> {
    let mut yard = Yard::open(|_| {}).await?;
    let secret = json!({ "org": "ana", "repo": "app", "name": "PASSWORD", "value": "swordfish-9000" });
    yard.ana.ask("secret.set", secret).await?;
    let home = std::env::var("HOME")?;
    let look = format!(
        "ls -d {home} /root /var /sys 2>&1 | grep -v 'No such' && exit 1\n\
         test \"$(id -u)\" = \"$(stat -c %u /work)\" || exit 2\n\
         test \"$(ls /proc | grep -c '^[0-9]')\" -lt 12 || exit 3\n\
         test \"$(tail -n +3 /proc/net/dev | grep -vc lo:)\" = 0 || exit 4\n\
         (echo > /usr/mark) 2>/dev/null && exit 5\n\
         (echo > /mark) 2>/dev/null && exit 6\n\
         unshare -Ur true 2>/dev/null && exit 7\n\
         (exec 3<>/dev/tcp/1.1.1.1/443) 2>/dev/null && exit 8\n\
         grep -q CapEff:.*0000000000000000 /proc/self/status || exit 9\n\
         mkdir out && echo built > out/app && chmod +x out/app && echo x > \"$HOME/x\"\n\
         echo \"password $PASSWORD\"; printf swordfish; sleep 1.5; printf -- '-9000\\n'\n"
    );
    let project = "[pipelines.build.jobs.make]\nrun = ['bash look.sh']\nsecrets = ['PASSWORD']\n\
                   outputs = ['out']\n\
                   [pipelines.build.jobs.use]\nneeds = ['make']\n\
                   run = ['test -x out/app', 'cat out/app deep/file', 'test -z \"$PASSWORD\"']\n";
    let files = [("oak.toml", project), ("look.sh", look.as_str()), ("deep/file", "here\n")];
    let run = yard.land(&files).await?;
    assert_eq!(run["state"], "passed", "{run:#}\n{}", yard.log(&run, "make").await?);
    let log = yard.log(&run, "make").await?;
    assert_eq!(log, "$ bash look.sh\npassword [hidden]\n[hidden]\n");
    assert!(yard.log(&run, "use").await?.contains("built\nhere\n"));
    let kept = &job(&run, "make")["result"]["report"]["outputs"];
    assert_eq!(kept[0]["path"], "out/app");
    assert_eq!(kept[0]["executable"], true);
    yard.close().await
}

#[tokio::test(flavor = "multi_thread")]
async fn a_job_runs_again_only_when_something_it_looked_at_changed() -> Any<()> {
    let mut yard = Yard::open(|_| {}).await?;
    let project = "[pipelines.test.jobs.unit]\n\
                   run = ['cat used', 'if test -e extra; then cat extra; fi', 'ls listed']\n";
    let start = [("oak.toml", project), ("used", "1\n"), ("unused", "1\n"), ("listed/a", "1")];
    let first = yard.land(&start).await?;
    assert_eq!(first["state"], "passed", "{first:#}");
    let mut last = first["number"].clone();
    for (path, text, reused) in [
        ("unused", "2\n", true),
        ("used", "2\n", false),
        ("listed/a", "2", true),
        ("listed/b", "1", false),
        ("extra", "now\n", false),
        ("other/file", "1\n", true),
    ] {
        let run = yard.land(&[(path, text)]).await?;
        assert_eq!(run["state"], "passed");
        let from = &job(&run, "unit")["reused_from"]["run"];
        if reused {
            assert_eq!(*from, last, "{path} made it run again");
        } else {
            assert!(from.is_null(), "{path} did not make it run again");
            last = run["number"].clone();
        }
    }
    yard.close().await
}

#[tokio::test(flavor = "multi_thread")]
async fn limits_and_cancelling_stop_a_job() -> Any<()> {
    let mut yard = Yard::open(|_| {}).await?;
    let project = "[pipelines.test.jobs.slow]\nrun = ['sleep 100']\ntimeout_seconds = 1\n\
                   [pipelines.test.jobs.greedy]\nmemory_mb = 64\n\
                   run = ['head -c 300m /dev/zero | tail -c 300m | wc -c']\n\
                   [pipelines.test.jobs.missing]\nrun = ['true']\noutputs = ['never/made']\n\
                   [pipelines.test.jobs.image]\nrun = ['true']\nimage = 'nope'\n";
    let run = yard.land(&[("oak.toml", project)]).await?;
    for (name, reason) in [
        ("slow", "it ran out of time after 1 seconds"),
        ("greedy", "it used more than 64 MB of memory"),
        ("missing", "it did not make its output 'never/made'"),
        ("image", "this runner has no directory for the image 'nope'"),
    ] {
        assert_eq!(job(&run, name)["state"], "failed");
        assert_eq!(job(&run, name)["reason"], reason);
    }

    let forever = "[pipelines.test.jobs.wait]\nrun = ['echo ready', 'sleep 1000']\n";
    let made = yard.change(&[("oak.toml", forever)])?;
    let id = yard.ana.land("ana", "app", made).await?;
    let number = yard.run_of(&id).await?["number"].clone();
    let begun = Instant::now();
    let place = json!({ "org": "ana", "repo": "app", "number": number, "job": "wait" });
    while !yard.ana.ask("job.log", place.clone()).await.is_ok_and(|log| log["text"].as_str().is_some_and(|text| text.contains("ready\n"))) {
        assert!(begun.elapsed() < Duration::from_secs(20), "the job's log never arrived");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    yard.ana.ask("run.cancel", json!({ "org": "ana", "repo": "app", "number": number })).await?;
    let runner = yard.runner.as_ref().ok_or("no runner")?;
    let begun = Instant::now();
    while runner.working() > 0 {
        assert!(begun.elapsed() < Duration::from_secs(40), "a cancelled job kept running");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    yard.close().await
}

#[tokio::test(flavor = "multi_thread")]
async fn a_job_reaches_only_the_hosts_it_named() -> Any<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let mut asked = [0u8; 4096];
            let _ = stream.read(&mut asked).await;
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\nhello\n").await;
        }
    });
    let mut yard = Yard::open(|_| {}).await?;
    let project = format!(
        "[pipelines.test.jobs.net]\nhosts = ['127.0.0.1:{port}']\n\
         run = ['unset no_proxy NO_PROXY; curl -sS http://127.0.0.1:{port}/x', \
         'unset no_proxy NO_PROXY; curl -sSp http://127.0.0.1:{port}/tunnel', \
         'if curl -sSf https://example.com/; then exit 1; fi']\n"
    );
    let run = yard.land(&[("oak.toml", &project)]).await?;
    let log = yard.log(&run, "net").await?;
    assert_eq!(run["state"], "passed", "{log}");
    assert_eq!(log.matches("\nhello\n").count(), 2, "{log}");
    assert!(log.contains("example.com:443 is not in this job's 'hosts'"), "{log}");
    yard.close().await
}

#[tokio::test(flavor = "multi_thread")]
async fn a_runner_that_leaves_hands_its_job_to_the_next() -> Any<()> {
    let mut yard = Yard::open(|_| {}).await?;
    let project = "[pipelines.test.jobs.slow]\nrun = ['echo start', 'sleep 3', 'echo end']\n";
    let made = yard.change(&[("oak.toml", project)])?;
    let id = yard.ana.land("ana", "app", made).await?;
    let runner = yard.runner.take().ok_or("no runner")?;
    let begun = Instant::now();
    while runner.working() == 0 {
        assert!(begun.elapsed() < Duration::from_secs(20), "the runner took no job");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    runner.stop().await;
    yard.runner = Some(oaktree_runner::Runner::start(yard.config.clone()).await?);
    let run = yard.finished(&id).await?;
    assert_eq!(run["state"], "passed");
    assert_eq!(job(&run, "slow")["attempt"], 2);
    assert_eq!(yard.log(&run, "slow").await?, "$ echo start\nstart\n$ sleep 3\n$ echo end\nend\n");
    yard.close().await
}

#[tokio::test(flavor = "multi_thread")]
async fn a_merge_queue_lands_what_real_jobs_accept_and_undoes_what_broke_later() -> Any<()> {
    let mut yard = Yard::open(|_| {}).await?;
    let at = |mut input: Value| {
        input["org"] = json!("ana");
        input["repo"] = json!("app");
        input
    };
    let project = "[pipelines.test.jobs.unit]\nrun = ['sh check.sh']\n";
    let check = "! grep -rl WRONG parts\n";
    let first = [("oak.toml", project), ("check.sh", check), ("parts/first", "right\n")];
    assert_eq!(yard.land(&first).await?["state"], "passed");
    let policy = json!({ "policy": { "merge_queue": true, "revert_broken": true } });
    yard.ana.ask("repo.set_policy", at(policy)).await?;
    for (name, text) in [("a", "right\n"), ("b", "WRONG\n"), ("c", "right\n")] {
        let made = yard.change(&[(&format!("parts/{name}"), text)])?;
        yard.ana.client.upload_objects("ana", "app", made.frames.into_iter().map(Ok)).await?;
        let review = json!({ "title": name, "branch": "main", "changes": [made.id] });
        let review = yard.ana.ask("review.create", at(review)).await?;
        let number = json!({ "number": review["number"] });
        yard.ana.ask("review.queue", at(number)).await?;
    }
    let mut ends = Vec::new();
    for number in 1..=3 {
        ends.push(
            yard.until(|| async {
                let found = yard.ana.ask("review.get", at(json!({ "number": number }))).await?;
                let out = found["queue"]["removed_because"].is_string();
                let state = found["review"]["state"].clone();
                Ok((out || state == "landed").then_some(state))
            })
            .await?,
        );
    }
    assert_eq!(ends, ["landed", "open", "landed"]);

    yard.ana.ask("repo.set_policy", at(json!({ "policy": { "revert_broken": true } }))).await?;
    let broken = yard.change(&[("parts/d", "WRONG\n")])?;
    yard.ana.land("ana", "app", broken).await?;
    let found = yard
        .until(|| async {
            let list = yard.ana.ask("breakage.list", at(json!({}))).await?;
            let found = list["items"][0].clone();
            Ok(found["undone_by"].is_string().then_some(found))
        })
        .await?;
    let undo: ObjectId = serde_json::from_value(found["undone_by"].clone())?;
    assert_eq!(yard.finished(&undo).await?["state"], "passed");
    yard.close().await
}
