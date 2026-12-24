use oaktree_runner::Config;
use oaktree_server::guide::topic;
use oaktree_testing::Any;
use oaktree_testing::scrape::{check_commands, fenced};
use std::path::Path;

#[test]
fn the_operator_guide_sets_up_a_runner() -> Any<()> {
    let text = topic("runners").ok_or("no topic")?.text;
    let binary = Path::new(env!("CARGO_BIN_EXE_oak-runner"));
    assert_eq!(check_commands("oak-runner", binary, text)?, 3);
    let blocks = fenced(text, "toml runner");
    assert_eq!(blocks.len(), 2);
    for block in blocks {
        toml::from_str::<Config>(block)?;
    }
    Ok(())
}
