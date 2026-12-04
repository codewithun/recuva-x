use anyhow::Result;

pub fn analyze(path: &str) -> Result<()> {
    let analysis = super::analysis::analyze(path)?;

    analysis.print_report("DISK IMAGE ANALYSIS");

    Ok(())
}
