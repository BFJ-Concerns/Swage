//! Prints the fingerprint the store gives each file of schema definitions
//! named, one to a line, so that a recipe comparing two asks what the store
//! asks: `cargo run -p swage-storage --example schema_fingerprint -- <file>...`

fn main() -> Result<(), Box<dyn std::error::Error>> {
    for path in std::env::args_os().skip(1) {
        let definitions = std::fs::read_to_string(path)?;
        println!(
            "{}",
            swage_storage::sqlite::schema_fingerprint(&definitions)?
        );
    }
    Ok(())
}
