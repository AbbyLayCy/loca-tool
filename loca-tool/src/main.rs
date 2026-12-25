//! loca-tool: export / import Enshrouded localization text and UI fonts.
//!
//!   loca-tool export -g <game dir> -o texts_en.json [--lang En_Us]
//!   loca-tool fonts-export -g <game dir> -o <out dir>
//!   loca-tool import -g <game dir> [-i texts_vi.json --target En_Us] [--font 0=a.ttf --font 4=b.ttf]
//!
//! `import` ALWAYS rebuilds from the pristine enshrouded.kfc.bak, so give every change
//! (texts AND fonts) in the same command. Undo: kfc-parser.exe restore -g <game dir>

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Context, Result};
use clap::{Parser, Subcommand};
use kfc::container::{KFCFile, KFCReader, KFCReaderOptions, KFCWriteOptions, KFCWriter};
use kfc::guid::{ContentHash, ResourceId};
use kfc::reflection::{LookupKey, TypeRegistry};
use kfc::resource::value::{ConversionOptions, Value};

const FILE_NAME: &str = "enshrouded";
const COLLECTION_TYPE: &str = "keen::LocaTagCollectionResource";
const DATA_TYPE: &str = "keen::LocaTagCollectionResourceData";
const FONT_TYPE: &str = "keen::UiFontResource";

#[derive(Parser)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Write all texts of one language to a JSON file.
    Export {
        #[arg(short, long)]
        game_directory: PathBuf,
        #[arg(short, long)]
        output: PathBuf,
        #[arg(long, default_value = "En_Us")]
        lang: String,
    },
    /// Write every UI font file of the game into a folder.
    FontsExport {
        #[arg(short, long)]
        game_directory: PathBuf,
        #[arg(short, long)]
        output: PathBuf,
    },
    /// Replace texts of one language and/or UI fonts.
    Import {
        #[arg(short, long)]
        game_directory: PathBuf,
        /// JSON with [{"id":..,"text":..}, ...]
        #[arg(short, long)]
        input: Option<PathBuf>,
        /// The game language whose texts get replaced (select this language in-game).
        #[arg(long, default_value = "En_Us")]
        target: String,
        /// Language used as base for texts not in the input (default: same as target).
        #[arg(long)]
        base: Option<String>,
        /// Replace UI font number N with a font file: --font 0=C:\fonts\my.ttf (repeatable)
        #[arg(long = "font")]
        fonts: Vec<String>,
        /// Make Vietnamese letters (ơ ư and ạ ả ấ ầ ể ộ ...) use the game's own Noto Serif fonts
        /// instead of the Latin fonts that lack them. No font file is replaced.
        #[arg(long = "vi-glyphs")]
        vi_glyphs: bool,
        /// Diagnostic for --vi-glyphs: `same` = split ranges but keep the same Latin font,
        /// `regular` = only the Regular variant goes to Noto Serif.
        #[arg(long = "vi-test")]
        vi_test: Option<String>,
    },
}

fn main() -> Result<()> {
    match Cli::parse().cmd {
        Cmd::Export { game_directory, output, lang } => export(&game_directory, &output, &lang),
        Cmd::FontsExport { game_directory, output } => fonts_export(&game_directory, &output),
        Cmd::Import { game_directory, input, target, base, fonts, vi_glyphs, vi_test } => {
            let base = base.unwrap_or_else(|| target.clone());
            import(&game_directory, input.as_deref(), &target, &base, &fonts, vi_glyphs, vi_test.as_deref())
        }
    }
}

// ---------- context ----------

struct Ctx {
    registry: TypeRegistry,
    kfc: KFCFile,
    reader: KFCReader,
}

/// Opens the game data. If a backup (enshrouded.kfc.bak) exists it is used, because it
/// describes the ORIGINAL game; the current enshrouded.kfc may already contain our changes.
fn open(dir: &Path) -> Result<Ctx> {
    let ext = if dir.join("enshrouded.kfc.bak").exists() { "kfc.bak" } else { "kfc" };
    let kfc_path = dir.join(format!("{FILE_NAME}.{ext}"));
    let exe = dir.join("enshrouded.exe");
    let registry = TypeRegistry::load_from_executable(&exe)
        .map_err(|e| anyhow!("cannot read types from {}: {e}", exe.display()))?;
    let kfc = KFCFile::from_path(&kfc_path, false)?;
    let reader = KFCReader::new_with_options(
        dir,
        FILE_NAME,
        KFCReaderOptions { kfc_extension: ext, dat_extension: "dat", resource_extension: "kfc_resources" },
    )?;
    Ok(Ctx { registry, kfc, reader })
}

/// Reads the single resource of the given type.
fn load_single(ctx: &Ctx, type_name: &str) -> Result<(ResourceId, Value)> {
    let ty = ctx
        .registry
        .get_by_name(LookupKey::Qualified(type_name))
        .ok_or_else(|| anyhow!("type {type_name} not in registry"))?;
    let ids: Vec<ResourceId> = ctx.kfc.resources_by_type(ty.qualified_hash).copied().collect();
    let id = match ids.as_slice() {
        [one] => *one,
        other => bail!("expected exactly 1 {type_name}, found {}", other.len()),
    };
    let mut cursor = ctx.reader.new_cursor()?;
    let mut buf = Vec::new();
    if !cursor.read_resource_into(&id, &mut buf)? {
        bail!("resource {type_name} unreadable");
    }
    let value = Value::from_bytes_with_options(&ctx.registry, ty, &buf, ConversionOptions::HUMAN_READABLE)?;
    Ok((id, value))
}

fn read_content(ctx: &Ctx, hash: &ContentHash) -> Result<Vec<u8>> {
    let mut cursor = ctx.reader.new_cursor()?;
    let mut buf = Vec::new();
    if !cursor.read_content_into(hash, &mut buf)? {
        bail!("content {hash} not found in the game files");
    }
    Ok(buf)
}

// ---------- value helpers ----------

fn get_u32(v: &Value, key: &str) -> Result<u32> {
    v.as_struct()
        .and_then(|s| s.get(key))
        .and_then(|x| x.as_u64())
        .map(|x| x as u32)
        .ok_or_else(|| anyhow!("missing numeric field `{key}`"))
}

fn hash_from_value(v: &Value) -> Result<ContentHash> {
    Ok(ContentHash::new(get_u32(v, "size")?, get_u32(v, "hash0")?, get_u32(v, "hash1")?, get_u32(v, "hash2")?))
}

fn set_hash(v: &mut Value, h: &ContentHash) -> Result<()> {
    let s = v.as_struct_mut().ok_or_else(|| anyhow!("hash is not a struct"))?;
    for (k, val) in [("size", h.size()), ("hash0", h.hash0()), ("hash1", h.hash1()), ("hash2", h.hash2())] {
        *s.get_mut(k).ok_or_else(|| anyhow!("hash field `{k}` missing"))? = Value::UInt(val as u64);
    }
    Ok(())
}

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

fn read_texts(ctx: &Ctx, collection: &Value, lang: &str) -> Result<Value> {
    let idx = find_language(collection, lang)?;
    let entry = &collection.as_struct().unwrap()["languages"].as_array().unwrap()[idx];
    let hash_val = entry
        .as_struct()
        .and_then(|s| s.get("data"))
        .and_then(|d| d.as_struct())
        .and_then(|d| d.get("hash"))
        .ok_or_else(|| anyhow!("languages[{idx}].data.hash missing"))?;
    let bytes = read_content(ctx, &hash_from_value(hash_val)?)?;
    let ty = ctx
        .registry
        .get_by_name(LookupKey::Qualified(DATA_TYPE))
        .ok_or_else(|| anyhow!("type {DATA_TYPE} not in registry"))?;
    Ok(Value::from_bytes_with_options(&ctx.registry, ty, &bytes, ConversionOptions::HUMAN_READABLE)?)
}

fn font_hash_slot(font_res: &mut Value, idx: usize) -> Result<&mut Value> {
    let fonts = font_res
        .as_struct_mut()
        .and_then(|s| s.get_mut("fonts"))
        .and_then(|f| f.as_array_mut())
        .ok_or_else(|| anyhow!("`fonts` array not found"))?;
    let n = fonts.len();
    fonts
        .get_mut(idx)
        .and_then(|f| f.as_struct_mut())
        .and_then(|f| f.get_mut("fontFileData"))
        .and_then(|d| d.as_struct_mut())
        .and_then(|d| d.get_mut("hash"))
        .ok_or_else(|| anyhow!("font {idx} not found (game has {n} fonts, numbered from 0)"))
}

fn magic_ext(b: &[u8]) -> &'static str {
    match b.get(0..4) {
        Some([0, 1, 0, 0]) | Some(b"true") => "ttf",
        Some(b"OTTO") => "otf",
        Some(b"ttcf") => "ttc",
        Some(b"wOFF") => "woff",
        Some(b"wOF2") => "woff2",
        _ => "bin",
    }
}

// ---------- export ----------

fn export(dir: &Path, out: &Path, lang: &str) -> Result<()> {
    let ctx = open(dir)?;
    let (_, collection) = load_single(&ctx, COLLECTION_TYPE)?;
    let data = read_texts(&ctx, &collection, lang)?;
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

fn fonts_export(dir: &Path, out_dir: &Path) -> Result<()> {
    let ctx = open(dir)?;
    let (_, mut res) = load_single(&ctx, FONT_TYPE)?;
    std::fs::create_dir_all(out_dir)?;
    let mut i = 0usize;
    loop {
        let hash = match font_hash_slot(&mut res, i) {
            Ok(v) => hash_from_value(v)?,
            Err(_) => break,
        };
        let bytes = read_content(&ctx, &hash)?;
        let name = format!("font_{i:02}_{}bytes.{}", bytes.len(), magic_ext(&bytes));
        std::fs::write(out_dir.join(&name), &bytes)?;
        println!("{name}");
        i += 1;
    }
    println!("Exported {i} fonts to {}", out_dir.display());
    Ok(())
}

// ---------- import ----------

fn import(dir: &Path, input: Option<&Path>, target: &str, base: &str, font_args: &[String], vi_glyphs: bool, vi_test: Option<&str>) -> Result<()> {
    if input.is_none() && font_args.is_empty() && !vi_glyphs {
        bail!("nothing to do: give -i <texts.json> and/or --font N=<file>");
    }
    let kfc_path = dir.join("enshrouded.kfc");
    let bak_path = dir.join("enshrouded.kfc.bak");

    // Read everything the user supplied first, so a mistake aborts before anything is touched.
    let mut new_text: Option<HashMap<u32, String>> = None;
    if let Some(input) = input {
        let mut files: Vec<PathBuf> = Vec::new();
        if input.is_dir() {
            for e in std::fs::read_dir(input).context("cannot read input folder")? {
                let p = e?.path();
                if p.extension().map(|x| x.eq_ignore_ascii_case("json")).unwrap_or(false) {
                    files.push(p);
                }
            }
            files.sort();
            if files.is_empty() {
                bail!("no .json files in folder {}", input.display());
            }
        } else {
            files.push(input.to_path_buf());
        }
        let mut m = HashMap::new();
        for f in &files {
            let rows: Vec<serde_json::Value> = serde_json::from_str(
                std::fs::read_to_string(f).with_context(|| format!("cannot read {}", f.display()))?.trim_start_matches('\u{feff}'),
            )
            .with_context(|| format!("{} is not a valid JSON list", f.display()))?;
            for r in &rows {
                let id = r["id"].as_u64().ok_or_else(|| anyhow!("{}: row without numeric id", f.display()))? as u32;
                let text = r["text"].as_str().ok_or_else(|| anyhow!("{}: row {id} without text", f.display()))?;
                m.insert(id, text.to_string()); // later files win
            }
            println!("read {} ({} rows)", f.display(), rows.len());
        }
        new_text = Some(m);
    }
    let mut new_fonts: Vec<(usize, Vec<u8>)> = Vec::new();
    for a in font_args {
        let (n, path) = a.split_once('=').ok_or_else(|| anyhow!("--font must look like 0=C:\\path\\font.ttf"))?;
        let idx: usize = n.trim().parse().context("font number must be an integer")?;
        let bytes = std::fs::read(path.trim()).with_context(|| format!("cannot read font file {path}"))?;
        if !matches!(magic_ext(&bytes), "ttf" | "otf" | "ttc") {
            bail!("{path} is not a TTF/OTF font file");
        }
        new_fonts.push((idx, bytes));
    }

    // Always read from the pristine copy if a backup exists (see `open`).
    let mut ctx = open(dir)?;

    // If the game was updated after the backup was made, the backup is stale: refuse.
    if bak_path.exists() {
        let current = KFCFile::from_path(&kfc_path, false)?;
        if current.game_version() != ctx.kfc.game_version() {
            bail!(
                "enshrouded.kfc.bak is from another game version ({} vs {}). \
                 Delete enshrouded.kfc.bak and enshrouded_NNN.dat files created by this tool, or restore first.",
                ctx.kfc.game_version(),
                current.game_version()
            );
        }
    }

    let mut contents: Vec<(ContentHash, Vec<u8>)> = Vec::new();
    let mut resources: Vec<(ResourceId, Vec<u8>)> = Vec::new();

    if let Some(new_text) = &new_text {
        let (coll_id, mut collection) = load_single(&ctx, COLLECTION_TYPE)?;
        let mut data = read_texts(&ctx, &collection, base)?;
        let (mut replaced, mut kept) = (0usize, 0usize);
        let mut warnings: Vec<String> = Vec::new();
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
                        if let Some(old) = tag.as_struct().and_then(|st| st.get("text")).and_then(|v| v.as_string()) {
                            if markup_sig(old) != markup_sig(t) {
                                warnings.push(format!("{id}: markup differs from English | EN: {} | VI: {}", old.replace('\n', "\\n"), t.replace('\n', "\\n")));
                            }
                        }
                        *tag.as_struct_mut()
                            .unwrap()
                            .get_mut("text")
                            .ok_or_else(|| anyhow!("tag without text"))? = Value::String(t.clone());
                        replaced += 1;
                    }
                    None => kept += 1,
                }
            }
        }
        println!("{replaced} texts replaced, {kept} left as original English.");
        if !warnings.is_empty() {
            let log = dir.join("import_warnings.txt");
            std::fs::write(&log, warnings.join("\n")).ok();
            println!("WARNING: {} texts have different tags (<b>, %k ...) than English; see {}", warnings.len(), log.display());
        }

        let data_ty = ctx.registry.get_by_name(LookupKey::Qualified(DATA_TYPE)).ok_or_else(|| anyhow!("{DATA_TYPE} missing"))?;
        let new_bytes = data.to_bytes(&ctx.registry, data_ty)?;
        let new_hash = ContentHash::from_data(&new_bytes);

        let idx = find_language(&collection, target)?;
        {
            let langs = collection
                .as_struct_mut()
                .and_then(|s| s.get_mut("languages"))
                .and_then(|v| v.as_array_mut())
                .unwrap();
            let hv = langs[idx]
                .as_struct_mut()
                .and_then(|s| s.get_mut("data"))
                .and_then(|d| d.as_struct_mut())
                .and_then(|d| d.get_mut("hash"))
                .ok_or_else(|| anyhow!("target hash field missing"))?;
            set_hash(hv, &new_hash)?;
        }
        let coll_ty = ctx.registry.get_by_name(LookupKey::Qualified(COLLECTION_TYPE)).ok_or_else(|| anyhow!("collection type missing"))?;
        let coll_bytes = collection.to_bytes(&ctx.registry, coll_ty)?;
        contents.push((new_hash, new_bytes));
        resources.push((coll_id, coll_bytes));
    }

    if !new_fonts.is_empty() || vi_glyphs {
        let (font_id, mut res) = load_single(&ctx, FONT_TYPE)?;
        if vi_glyphs {
            vi_glyph_fix(&mut res, vi_test)?;
        }
        for (idx, bytes) in &new_fonts {
            let h = ContentHash::from_data(bytes);
            set_hash(font_hash_slot(&mut res, *idx)?, &h)?;
            println!("font {idx} replaced ({} bytes)", bytes.len());
            contents.push((h, bytes.clone()));
        }
        let ty = ctx.registry.get_by_name(LookupKey::Qualified(FONT_TYPE)).ok_or_else(|| anyhow!("font type missing"))?;
        resources.push((font_id, res.to_bytes(&ctx.registry, ty)?));
    }

    // Backup (only once), then write incrementally against the pristine file.
    if !bak_path.exists() {
        std::fs::copy(&kfc_path, &bak_path).context("cannot create enshrouded.kfc.bak")?;
        println!("Backup created: {}", bak_path.display());
    }

    let Ctx { registry, mut kfc, reader } = ctx;
    drop(reader);
    // Data files created by a previous run of this tool (beyond the original ones) get rewritten.
    let mut options = KFCWriteOptions::default();
    options.overwrite_containers = true;
    options.truncate_containers = true;
    let mut writer = KFCWriter::new_incremental_with_options(dir, FILE_NAME, &mut kfc, &registry, options)?;
    for (h, b) in &contents {
        writer.write_content(h, b)?;
    }
    for (id, b) in &resources {
        writer.write_resource(id, b)?;
    }
    writer.finalize().map_err(|e| anyhow!("finalize failed: {e}"))?;

    println!("Done. Undo: kfc-parser.exe restore -g \"{}\"", dir.display());
    Ok(())
}


// ---------- Vietnamese glyph routing ----------

/// Rune ranges the Latin fonts lack: ƠơƯư and the whole Latin Extended Additional block.
const VI_CUTS: [(u64, u64); 3] = [(416, 417), (431, 432), (7680, 7935)];
/// Harmonique font index -> Noto Serif font index (same variant).
const VI_MAP: [(u64, u64); 4] = [(0, 10), (4, 15), (24, 26), (8, 27)];

fn uint_of(v: &Value, key: &str) -> Option<u64> {
    match v.as_struct()?.get(key)? {
        Value::UInt(n) => Some(*n),
        Value::SInt(n) => Some(*n as u64),
        _ => None,
    }
}

fn mk_range(template: &Value, a: u64, b: u64) -> Value {
    let mut r = template.clone();
    let st = r.as_struct_mut().unwrap();
    *st.get_mut("firstRune").unwrap() = Value::UInt(a);
    *st.get_mut("lastRune").unwrap() = Value::UInt(b);
    r
}

fn vi_glyph_fix(res: &mut Value, test: Option<&str>) -> Result<()> {
    let groups = res
        .as_struct_mut()
        .and_then(|s| s.get_mut("languageGroups"))
        .and_then(|g| g.as_array_mut())
        .ok_or_else(|| anyhow!("`languageGroups` not found"))?;
    let mut done = 0;
    for g in groups.iter_mut() {
        let st = g.as_struct_mut().ok_or_else(|| anyhow!("group is not a struct"))?;
        if !matches!(st.get("isDefaultLanguageGroup"), Some(Value::Bool(true))) {
            continue;
        }
        let sets = st
            .get_mut("glyphSets")
            .and_then(|v| v.as_array_mut())
            .ok_or_else(|| anyhow!("`glyphSets` not found"))?;
        let mut added: Vec<Value> = Vec::new();
        for gs in sets.iter_mut() {
            let Some(fi) = uint_of(gs, "fontIndex") else { continue };
            let Some(&(_, mut noto)) = VI_MAP.iter().find(|(h, _)| *h == fi) else { continue };
            match test {
                Some("same") => noto = fi,
                Some("regular") if fi != 0 => continue,
                _ => {}
            }
            let ranges = gs
                .as_struct()
                .and_then(|s| s.get("ranges"))
                .and_then(|r| r.as_array())
                .ok_or_else(|| anyhow!("`ranges` not found"))?
                .to_vec();
            let template = ranges.first().ok_or_else(|| anyhow!("empty ranges"))?.clone();
            // subtract the cuts from the Latin font's ranges
            let mut kept: Vec<(u64, u64)> = Vec::new();
            for r in &ranges {
                let (mut a, b) = (uint_of(r, "firstRune").unwrap_or(0), uint_of(r, "lastRune").unwrap_or(0));
                let mut cuts: Vec<(u64, u64)> =
                    VI_CUTS.iter().copied().filter(|(x, y)| *x >= a && *y <= b).collect();
                cuts.sort();
                for (x, y) in cuts {
                    if x > a {
                        kept.push((a, x - 1));
                    }
                    a = y + 1;
                }
                if a <= b {
                    kept.push((a, b));
                }
            }
            *gs.as_struct_mut().unwrap().get_mut("ranges").unwrap() =
                Value::Array(kept.iter().map(|&(a, b)| mk_range(&template, a, b)).collect());
            // new glyph set for the same variant, served by Noto Serif
            let mut ns = gs.clone();
            let nst = ns.as_struct_mut().unwrap();
            *nst.get_mut("fontIndex").unwrap() = Value::UInt(noto);
            *nst.get_mut("ranges").unwrap() =
                Value::Array(VI_CUTS.iter().map(|&(a, b)| mk_range(&template, a, b)).collect());
            added.push(ns);
            done += 1;
        }
        sets.extend(added);
    }
    if done != 4 && test != Some("regular") {
        bail!("expected to patch 4 Latin glyph sets, patched {done}");
    }
    println!("Vietnamese glyph routing added (4 glyph sets -> Noto Serif)");
    Ok(())
}


/// Sorted list of markup tokens (<...>, %k.., {..}) so that a translation can be compared with its English original.
fn markup_sig(t: &str) -> Vec<String> {
    let c: Vec<char> = t.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < c.len() {
        match c[i] {
            '<' => {
                if let Some(j) = c[i..].iter().position(|&x| x == '>') {
                    out.push(c[i..=i + j].iter().collect());
                    i += j;
                }
            }
            '{' => {
                if let Some(j) = c[i..].iter().position(|&x| x == '}') {
                    out.push(c[i..=i + j].iter().collect());
                    i += j;
                }
            }
            '%' => {
                let mut j = i + 1;
                while j < c.len() && c[j].is_ascii_alphabetic() {
                    j += 1;
                }
                if j > i + 1 {
                    out.push(c[i..j].iter().collect());
                    i = j - 1;
                }
            }
            _ => {}
        }
        i += 1;
    }
    out.sort();
    out
}
