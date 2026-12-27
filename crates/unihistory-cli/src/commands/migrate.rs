use anyhow::Result;
use unihistory_core::UniHistory;

pub(crate) fn run() -> Result<()> {
    let mut migrated = UniHistory::migrate()?;
    let history = UniHistory::open()?;
    migrated.exports = unihistory_adapters::migrate_exports(&history)?;
    if migrated.relocated {
        println!("Relocated legacy baton directories");
    }
    if migrated.converted > 0 {
        println!(
            "{} sessions converted from the old layout",
            migrated.converted
        );
    }
    if migrated.rewritten > 0 {
        println!("{} sessions had call ids rewritten", migrated.rewritten);
    }
    if migrated.merged > 0 {
        println!(
            "{} redundant forks merged into the sessions they forked from",
            migrated.merged
        );
    }
    if migrated.corrected > 0 {
        println!(
            "{} sessions had project remotes corrected",
            migrated.corrected
        );
    }
    if migrated.exports > 0 {
        println!(
            "{} local exported sessions updated from legacy markers",
            migrated.exports
        );
    }
    if !migrated.relocated
        && migrated.converted == 0
        && migrated.rewritten == 0
        && migrated.merged == 0
        && migrated.corrected == 0
        && migrated.exports == 0
    {
        println!("Nothing needed migrating");
    }

    Ok(())
}
