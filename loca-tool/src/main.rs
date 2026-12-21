//! loca-tool: export / import the Enshrouded localization text (LocaTagCollectionResource).
//!
//!   loca-tool export -g <game dir> -o texts_en.json [--lang En_Us]
//!   loca-tool import -g <game dir> -i texts_vi.json [--target En_Us]
//!
//! `import` backs up enshrouded.kfc to enshrouded.kfc.bak first (same convention as
//! kfc-parser). Undo with: kfc-parser.exe restore -g <game dir>

use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Context, Result};
use clap::{Parser, Subcommand};
use kfc::container::{KFCFile, KFCReader, KFCWriter};
use kfc::guid::{ContentHash, ResourceId};
use kfc::reflection::{LookupKey, TypeRegistry};
use kfc::resource::value::{ConversionOptions, Value};

const FILE_NAME: &str = "enshrouded";
const COLLECTION_TYPE: &str = "keen::LocaTagCollectionResource";
const DATA_TYPE: &str = "keen::LocaTagCollectionResourceData";

#[derive(Parser)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Write all texts of one language to a JSON file ([{"id":..,"text":..}, ...]).
    Export {
        #[arg(short, long)]
        game_directory: PathBuf,
        #[arg(short, long)]
        output: PathBuf,
        #[arg(long, default_value = "En_Us")]
        lang: String,
    },
    /// Replace the texts of one language with the texts from a JSON file.
    Import {
        #[arg(short, long)]
        game_directory: PathBuf,
        #[arg(short, long)]
        input: PathBuf,
        /// The game language whose texts get replaced (select this language in-game).
        #[arg(long, default_value = "En_Us")]
        target: String,
        /// Language whose structure/argument data is used as the base (default: same as target).
        #[arg(long)]
        base: Option<String>,
    },
}

fn main() -> Result<()> {
    match Cli::parse().cmd {
        Cmd::Export { game_directory, output, lang } => export(&game_directory, &output, &lang),
        Cmd::Import { game_directory, input, target, base } => {
            let base = base.unwrap_or_else(|| target.clone());
            import(&game_directory, &input, &target, &base)
        }
    }
}

// ---------- helpers ----------

fn load_registry(dir: &Path) -> Result<TypeRegistry> {
    let exe = dir.join("enshrouded.exe");
    TypeRegistry::load_from_executable(&exe)
        .map_err(|e| anyhow!("cannot read types from {}: {e}", exe.display()))
}

fn get_u32(v: &Value, key: &str) -> Result<u32> {
    v.as_struct()
        .and_then(|s| s.get(key))
        .and_then(|x| x.as_u64())
        .map(|x| x as u32)
        .ok_or_else(|| anyhow!("missing numeric field `{key}`"))
}

fn hash_from_value(v: &Value) -> Result<ContentHash> {
    Ok(ContentHash::new(
        get_u32(v, "size")?,
        get_u32(v, "hash0")?,
        get_u32(v, "hash1")?,
        get_u32(v, "hash2")?,
    ))
}

fn set_hash(v: &mut Value, h: &ContentHash) -> Result<()> {
    let s = v.as_struct_mut().ok_or_else(|| anyhow!("hash is not a struct"))?;
    for (k, val) in [("size", h.size()), ("hash0", h.hash0()), ("hash1", h.hash1()), ("hash2", h.hash2())] {
        *s.get_mut(k).ok_or_else(|| anyhow!("hash field `{k}` missing"))? = Value::UInt(val as u64);
    }
    Ok(())
}

/// Index of the entry in `languages` whose `language` equals `lang`.
fn find_language(collection: &Value, lang: &str) -> Result<usize> {
    let langs = collection
        .as_struct()
        .and_then(|s| s.get("languages"))
        .and_then(|l| l.as_array())
        .ok_or_else(|| anyhow!("`languages` array not found"))?;
    for (i, entry) in langs.iter().enumerate() {
        let name = entry.as_struct().and_then(|s| s.get("language")).and_then(|v| v.as_string());
        if name.map(|n| n.as_str()) == Some(lang) {
            return Ok(i);
        }
    }
    let names: Vec<_> = langs
        .iter()
        .filter_map(|e| e.as_struct().and_then(|s| s.get("language")).and_then(|v| v.as_string()).cloned())
        .collect();
    bail!("language `{lang}` not found; available: {names:?}")
}

fn tag_id(tag: &Value) -> Result<u32> {
    tag.as_struct()
        .and_then(|s| s.get("id"))
        .and_then(|id| id.as_struct())
        .and_then(|id| id.get("value"))
        .and_then(|v| v.as_u64())
        .map(|v| v as u32)
        .ok_or_else(|| anyhow!("tag without id.value"))
}

struct Loaded {
    registry: TypeRegistry,
    kfc: KFCFile,
    collection_id: ResourceId,
    collection: Value,
}

fn load_collection(dir: &Path, kfc_path: &Path) -> Result<(Loaded, KFCReader)> {
    let registry = load_registry(dir)?;
    let kfc = KFCFile::from_path(kfc_path, false)?;
    let ty = registry
        .get_by_name(LookupKey::Qualified(COLLECTION_TYPE))
        .ok_or_else(|| anyhow!("type {COLLECTION_TYPE} not in registry"))?;

    let ids: Vec<ResourceId> = kfc.resources_by_type(ty.qualified_hash).copied().collect();
    let collection_id = match ids.as_slice() {
        [one] => *one,
        other => bail!("expected exactly 1 {COLLECTION_TYPE}, found {}", other.len()),
    };

    let reader = KFCReader::new(dir, FILE_NAME)?;
    let mut cursor = reader.new_cursor()?;
    let mut buf = Vec::new();
    if !cursor.read_resource_into(&collection_id, &mut buf)? {
        bail!("collection resource unreadable");
    }
    let collection = Value::from_bytes_with_options(&registry, ty, &buf, ConversionOptions::HUMAN_READABLE)?;
    drop(cursor);
    Ok((Loaded { registry, kfc, collection_id, collection }, reader))
}

fn read_texts(l: &Loaded, reader: &KFCReader, lang: &str) -> Result<(ContentHash, Value)> {
    let idx = find_language(&l.collection, lang)?;
    let entry = &l.collection.as_struct().unwrap()["languages"].as_array().unwrap()[idx];
    let hash_val = entry
        .as_struct()
        .and_then(|s| s.get("data"))
        .and_then(|d| d.as_struct())
        .and_then(|d| d.get("hash"))
        .ok_or_else(|| anyhow!("languages[{idx}].data.hash missing"))?;
    let hash = hash_from_value(hash_val)?;

    let mut cursor = reader.new_cursor()?;
    let mut buf = Vec::new();
    if !cursor.read_content_into(&hash, &mut buf)? {
        bail!("content {hash} for `{lang}` not found in the game files");
    }
    let ty = l
        .registry
        .get_by_name(LookupKey::Qualified(DATA_TYPE))
        .ok_or_else(|| anyhow!("type {DATA_TYPE} not in registry"))?;
    let data = Value::from_bytes_with_options(&l.registry, ty, &buf, ConversionOptions::HUMAN_READABLE)?;
    Ok((hash, data))
}

// ---------- export ----------

fn export(dir: &Path, out: &Path, lang: &str) -> Result<()> {
    let kfc_path = dir.join("enshrouded.kfc");
    let (l, reader) = load_collection(dir, &kfc_path)?;
    let (_, data) = read_texts(&l, &reader, lang)?;
    let tags = data
        .as_struct()
        .and_then(|s| s.get("tags"))
        .and_then(|t| t.as_array())
        .ok_or_else(|| anyhow!("`tags` array not found in data"))?;

    let mut rows = Vec::with_capacity(tags.len());
    for tag in tags {
        let text = tag
            .as_struct()
            .and_then(|s| s.get("text"))
            .and_then(|t| t.as_string())
            .cloned()
            .unwrap_or_default();
        rows.push(serde_json::json!({ "id": tag_id(tag)?, "text": text }));
    }
    std::fs::write(out, serde_json::to_string_pretty(&rows)?)?;
    println!("Exported {} texts ({lang}) to {}", rows.len(), out.display());
    Ok(())
}

// ---------- import ----------

fn import(dir: &Path, input: &Path, target: &str, base: &str) -> Result<()> {
    let kfc_path = dir.join("enshrouded.kfc");
    let bak_path = dir.join("enshrouded.kfc.bak");

    // Read the new texts first, so a bad file aborts before anything is touched.
    let rows: Vec<serde_json::Value> =
        serde_json::from_str(&std::fs::read_to_string(input).context("cannot read input json")?)?;
    let mut new_text = std::collections::HashMap::new();
    for r in &rows {
        let id = r["id"].as_u64().ok_or_else(|| anyhow!("row without numeric id"))? as u32;
        let text = r["text"].as_str().ok_or_else(|| anyhow!("row {id} without text"))?;
        new_text.insert(id, text.to_string());
    }

    // Always read from the pristine copy if a backup exists.
    let source_kfc = if bak_path.exists() { bak_path.clone() } else { kfc_path.clone() };
    let (mut l, reader) = load_collection_from(dir, &source_kfc)?;

    let (_, mut data) = read_texts(&l, &reader, base)?;
    let mut replaced = 0usize;
    let mut kept = 0usize;
    {
        let tags = data
            .as_struct_mut()
            .and_then(|s| s.get_mut("tags"))
            .and_then(|t| t.as_array_mut())
            .ok_or_else(|| anyhow!("`tags` not found"))?;
        for tag in tags.iter_mut() {
            let id = tag_id(tag)?;
            match new_text.get(&id) {
                Some(t) => {
                    *tag.as_struct_mut().unwrap().get_mut("text").ok_or_else(|| anyhow!("tag without text"))? =
                        Value::String(t.clone());
                    replaced += 1;
                }
                None => kept += 1,
            }
        }
    }
    println!("{replaced} texts replaced, {kept} left as original English.");

    let data_ty = l
        .registry
        .get_by_name(LookupKey::Qualified(DATA_TYPE))
        .ok_or_else(|| anyhow!("type {DATA_TYPE} missing"))?;
    let new_bytes = data.to_bytes(&l.registry, data_ty)?;
    let new_hash = ContentHash::from_data(&new_bytes);

    // Point `target` at the new content.
    let idx = find_language(&l.collection, target)?;
    {
        let langs = l
            .collection
            .as_struct_mut()
            .and_then(|s| s.get_mut("languages"))
            .and_then(|v| v.as_array_mut())
            .unwrap();
        let hash_val = langs[idx]
            .as_struct_mut()
            .and_then(|s| s.get_mut("data"))
            .and_then(|d| d.as_struct_mut())
            .and_then(|d| d.get_mut("hash"))
            .ok_or_else(|| anyhow!("target hash field missing"))?;
        set_hash(hash_val, &new_hash)?;
    }
    let coll_ty = l
        .registry
        .get_by_name(LookupKey::Qualified(COLLECTION_TYPE))
        .ok_or_else(|| anyhow!("collection type missing"))?;
    let coll_bytes = l.collection.to_bytes(&l.registry, coll_ty)?;

    // Backup (only once), then write incrementally against the pristine file.
    if !bak_path.exists() {
        std::fs::copy(&kfc_path, &bak_path).context("cannot create enshrouded.kfc.bak")?;
        println!("Backup created: {}", bak_path.display());
    }
    drop(reader);

    let mut writer = KFCWriter::new_incremental(dir, FILE_NAME, &mut l.kfc, &l.registry)?;
    writer.write_content(&new_hash, &new_bytes)?;
    writer.write_resource(&l.collection_id, &coll_bytes)?;
    writer.finalize().map_err(|e| anyhow!("finalize failed: {e}"))?;

    println!("Done. In game, choose the language `{target}`. Undo: kfc-parser.exe restore -g \"{}\"", dir.display());
    Ok(())
}

fn load_collection_from(dir: &Path, kfc_path: &Path) -> Result<(Loaded, KFCReader)> {
    load_collection(dir, kfc_path)
}
