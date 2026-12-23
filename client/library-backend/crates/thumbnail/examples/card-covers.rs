//! Generate real card JPEGs and a TSV size report from source covers.
//! cargo run -p thumbnail --example card-covers -- OUTPUT_DIR SOURCE.jpg ...
use std::fs;
use std::path::PathBuf;

fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let mut args = std::env::args_os().skip(1);
    let output = PathBuf::from(args.next().ok_or("usage: card-covers OUTPUT_DIR SOURCE.jpg ...")?);
    fs::create_dir_all(&output)?;
    println!("key\tsource_width\tsource_height\tcard_width\tcard_height");
    for source in args.map(PathBuf::from) {
        let stem = source.file_stem().and_then(|name| name.to_str()).ok_or("cover has no file stem")?;
        let key = stem.strip_suffix("-detail").unwrap_or(stem);
        let bytes = fs::read(&source)?;
        let (source_width, source_height) = image::ImageReader::new(std::io::Cursor::new(&bytes)).with_guessed_format()?.into_dimensions()?;
        let card = thumbnail::thumbnail_from_bytes(&bytes)?;
        let (card_width, card_height) = image::ImageReader::new(std::io::Cursor::new(&card)).with_guessed_format()?.into_dimensions()?;
        fs::write(output.join(format!("{key}.jpg")), card)?;
        println!("{key}\t{source_width}\t{source_height}\t{card_width}\t{card_height}");
    }
    Ok(())
}
