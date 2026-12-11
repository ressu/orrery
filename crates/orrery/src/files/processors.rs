//! Processors: tools that convert non-G-code formats, transform G-code, or enrich metadata
//! (docs/design/2026-11-27-file-tools.md).
//!
//! UFP, sliced 3MF, and PrusaSlicer's binary G-code are built in. `[processor.<name>]` in
//! `orrery.toml` changes a built-in processor or adds a custom one.
//!
//! Every processor uses `<input> <work_dir>` and writes only into its work folder, returning an
//! [`Output`]. [`super::place`] puts what it lists in place.

use std::io::{Read as _, Write as _};
use std::path::Path;
use std::time::Duration;

use anyhow::{Result, bail};

use super::work::{DEFAULT_TIMEOUT, WorkDir};
pub use super::work::{OUTPUT_VERSION, Output, Thumbnail};
use crate::config::Config;
use crate::presets::{PresetProcessor, Presets};

/// Maximum uncompressed bytes extracted from a single archive entry.
const MAX_ENTRY_SIZE: u64 = 512 * 1024 * 1024;

/// Gcode is read by Orrery's own metadata code, never by a format-specific processor.
const GCODE_EXTS: &[&str] = &[".gcode", ".g", ".gco", ".nc"];

/// Where a UFP file keeps its gcode and its picture.
const UFP_MODEL: &str = "3D/model.gcode";
const UFP_THUMBNAIL: &str = "Metadata/thumbnail.png";

/// The cache, in the gcodes folder, where Klipper can print from it. Clients can't reach it.
pub const CACHE_DIR: &str = ".cache";

/// When a processor runs automatically.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Postprocess {
    /// Run on upload / file watch / scan (synchronously if `priority < 0`, asynchronously if `priority >= 0`).
    Upload,
    /// Run synchronously on `start_print` if not yet processed.
    Print,
    /// Run on upload/watch, and synchronously on `start_print` if not yet processed.
    Always,
    /// Only run when explicitly triggered.
    Manual,
}

impl Postprocess {
    pub fn runs_on_upload(self) -> bool {
        matches!(self, Self::Upload | Self::Always)
    }

    pub fn runs_on_print(self) -> bool {
        matches!(self, Self::Print | Self::Always)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Upload => "upload",
            Self::Print => "print",
            Self::Always => "always",
            Self::Manual => "manual",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum ProcessorCommand {
    Ufp,
    Sliced3mf,
    Bgcode,
    GcodeMetadata,
    Command(Vec<String>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Processor {
    pub name: String,
    /// Lowercase, with its dot, when this processor handles a specific non-G-code format.
    /// `None` for G-code processors (which run on G-code files and on G-code produced by an
    /// earlier processor in the chain).
    pub extension: Option<String>,
    run: ProcessorCommand,
    timeout: Duration,
    pub priority: i64,
    pub postprocess: Postprocess,
}

#[derive(Debug, Default)]
pub struct Processors {
    list: Vec<Processor>,
}

impl Processors {
    pub fn new(config: &Config, presets: &Presets) -> Result<Self> {
        let preset_procs: Vec<(&'static str, &PresetProcessor)> = presets.processors().collect();
        let mut names: Vec<String> = preset_procs.iter().map(|(n, _)| (*n).to_owned()).collect();
        for section in config.section_names("processor ") {
            let name = section["processor ".len()..].to_owned();
            if !names.contains(&name) {
                names.push(name);
            }
        }
        let mut list: Vec<Processor> = Vec::new();
        for name in names {
            if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') {
                bail!("[processor.{name}]: a processor name may use letters, digits, '_' and '-'");
            }
            let section = format!("processor {name}");
            let preset = preset_procs.iter().find(|(n, _)| *n == name).map(|(_, p)| *p);
            // A preset processor without a table isn't read as a section, so that server.config
            // shows only what the config has.
            if config.section_json(&section).is_none() {
                if let Some(p) = preset {
                    list.push(Processor {
                        name,
                        extension: p.extension.map(str::to_owned),
                        run: p.command.clone(),
                        timeout: Duration::from_secs_f64(p.timeout),
                        priority: p.priority,
                        postprocess: p.postprocess,
                    });
                }
                continue;
            }
            let s = config.section(&section);
            if !s.get_bool("enabled", true)? {
                continue;
            }
            let raw_ext = match (s.get_opt_str("extension"), preset) {
                (Some(e), _) => Some(e),
                (None, Some(p)) => p.extension.map(str::to_owned),
                (None, None) => None,
            };
            let extension = if let Some(ext) = raw_ext {
                let ext = ext.to_lowercase();
                if !ext.starts_with('.') || ext.len() < 2 || ext.contains('/') {
                    bail!(
                        "[processor.{name}] extension: expected a file extension with its dot, such as \".{name}\", got {ext:?}"
                    );
                }
                // An extension can have parts, such as `.gcode.3mf`, which a sliced 3MF has.
                if ext[1..].split('.').any(str::is_empty) {
                    bail!("[processor.{name}] extension: expected a file extension such as \".{name}\", got {ext:?}");
                }
                if GCODE_EXTS.contains(&ext.as_str()) {
                    None
                } else {
                    Some(ext)
                }
            } else {
                None
            };
            let run = match super::work::parse_command(&format!("processor.{name}"), s.get_value("command"))? {
                None if preset.is_some() => preset.expect("preset").command.clone(),
                None => bail!("[processor.{name}]: command is missing: the program that processes files"),
                Some(w) => ProcessorCommand::Command(w),
            };
            let timeout = s.get_float("timeout", preset.map_or(DEFAULT_TIMEOUT, |p| p.timeout))?;
            if !(timeout > 0.0 && timeout.is_finite()) {
                bail!("[processor.{name}] timeout: expected a number of seconds above 0, got {timeout}");
            }
            let default_priority = preset.map_or(0, |p| p.priority);
            let priority = s.get_int("priority", default_priority)?;
            let default_postprocess = preset.map_or(Postprocess::Always, |p| p.postprocess).as_str();
            let postprocess = match s.get_str("postprocess", default_postprocess).to_lowercase().as_str() {
                "upload" => Postprocess::Upload,
                "print" => Postprocess::Print,
                "always" => Postprocess::Always,
                "manual" | "never" => Postprocess::Manual,
                other => {
                    bail!(
                        "[processor.{name}] postprocess: expected \"upload\", \"print\", \"always\", or \"manual\", got {other:?}"
                    )
                }
            };
            list.push(Processor {
                name,
                extension,
                run,
                timeout: Duration::from_secs_f64(timeout),
                priority,
                postprocess,
            });
        }
        // Lower priority runs first; ties are broken alphabetically by name.
        list.sort_by(|a, b| a.priority.cmp(&b.priority).then_with(|| a.name.cmp(&b.name)));
        Ok(Self { list })
    }

    /// The format processor for a file's extension, the longest that matches, so `.gcode.3mf`
    /// wins over `.3mf`. G-code files have none: Orrery reads them itself.
    pub fn for_path(&self, name: &str) -> Option<&Processor> {
        // ASCII only, so the name keeps its length, and the extension can be cut off it.
        let base = name.rsplit('/').next().unwrap_or(name).to_ascii_lowercase();
        self.list
            .iter()
            .filter_map(|p| {
                let ext = p.extension.as_deref()?;
                (base.len() > ext.len() && base.ends_with(ext)).then_some((ext.len(), p))
            })
            .max_by_key(|(len, _)| *len)
            .map(|(_, p)| p)
    }

    /// All configured processors in priority order (tie-broken by name).
    pub fn iter(&self) -> impl Iterator<Item = &Processor> {
        self.list.iter()
    }

    /// Looks up an enabled processor by name.
    pub fn get(&self, name: &str) -> Option<&Processor> {
        self.list.iter().find(|p| p.name == name)
    }

    /// Format-specific processors (those configured with an `extension`).
    pub fn format_processors(&self) -> impl Iterator<Item = &Processor> {
        self.list.iter().filter(|p| p.extension.is_some())
    }

    /// Whether a processor handles files with this extension, such as `.ufp`.
    pub fn handles_extension(&self, extension: &str) -> bool {
        self.list.iter().any(|p| p.extension.as_deref() == Some(extension))
    }

    /// Whether `proc` applies to `rel`: G-code processors apply to all printable files, while
    /// format processors apply when their `extension` matches the longest-extension match for `rel`.
    pub fn applies_to(&self, proc: &Processor, rel: &str) -> bool {
        match &proc.extension {
            None => true,
            Some(_) => self.for_path(rel).is_some_and(|fp| fp.extension == proc.extension),
        }
    }

    pub fn has_upload(&self) -> bool {
        self.list.iter().any(|p| p.postprocess.runs_on_upload())
    }
}

impl Processor {
    pub fn is_gcode_metadata(&self) -> bool {
        matches!(self.run, ProcessorCommand::GcodeMetadata)
    }

    pub fn command_args(&self) -> Option<&[String]> {
        match &self.run {
            ProcessorCommand::Command(cmd) => Some(cmd.as_slice()),
            _ => None,
        }
    }

    /// Runs the processor on `file`, writing into `work`.
    pub async fn process(&self, file: &Path, work: &WorkDir, cwd: &Path) -> Result<Output, String> {
        self.process_with_command(file, work, cwd, None).await
    }

    /// Runs the processor on `file`, writing into `work`, optionally overriding the external command.
    pub async fn process_with_command(
        &self,
        file: &Path,
        work: &WorkDir,
        cwd: &Path,
        command_override: Option<&[String]>,
    ) -> Result<Output, String> {
        let output = match (&self.run, command_override) {
            (_, Some(command)) if matches!(self.run, ProcessorCommand::Command(_)) => {
                let ext = self.extension.as_deref().unwrap_or(".gcode");
                let input = work
                    .link_input(file, ext)
                    .map_err(|e| format!("can't give the processor {}: {e}", file.display()))?;
                super::work::run_command(
                    &format!("[processor.{}]", self.name),
                    command,
                    &input,
                    &work.dir,
                    cwd,
                    self.timeout,
                )
                .await?
            }
            (ProcessorCommand::Ufp | ProcessorCommand::Sliced3mf | ProcessorCommand::Bgcode, _) => {
                let (file, dir, run) = (file.to_path_buf(), work.dir.clone(), self.run.clone());
                let job = super::work::low_priority(move || {
                    let read = match run {
                        ProcessorCommand::Ufp => read_ufp(&file, &dir),
                        ProcessorCommand::Sliced3mf => read_sliced_3mf(&file, &dir),
                        _ => read_bgcode(&file, &dir),
                    };
                    read.map_err(|e| format!("{e:#}"))
                });
                match tokio::time::timeout(self.timeout, job).await {
                    Err(_) => return Err(self.too_long()),
                    Ok(None) => return Err("the processor stopped".into()),
                    Ok(Some(r)) => r?,
                }
            }
            (ProcessorCommand::GcodeMetadata, _) => {
                let (file, dir) = (file.to_path_buf(), work.dir.clone());
                let job = tokio::task::spawn_blocking(move || {
                    super::metadata::extract(&file, &dir).map_err(|e| format!("{e:#}"))
                });
                match tokio::time::timeout(self.timeout, job).await {
                    Err(_) => return Err(self.too_long()),
                    Ok(Err(e)) => return Err(format!("the metadata reader stopped: {e}")),
                    Ok(Ok(r)) => r?,
                }
            }
            (ProcessorCommand::Command(command), _) => {
                let ext = self.extension.as_deref().unwrap_or(".gcode");
                let input = work
                    .link_input(file, ext)
                    .map_err(|e| format!("can't give the processor {}: {e}", file.display()))?;
                super::work::run_command(
                    &format!("[processor.{}]", self.name),
                    command,
                    &input,
                    &work.dir,
                    cwd,
                    self.timeout,
                )
                .await?
            }
        };
        if output.version.is_some_and(|v| v != OUTPUT_VERSION) {
            return Err(format!(
                "[processor.{}] gave a result of version {:?}; Orrery reads {OUTPUT_VERSION}",
                self.name, output.version
            ));
        }
        if self.extension.is_some() && output.gcode.is_none() {
            return Err(format!("[processor.{}] gave no gcode to print", self.name));
        }
        Ok(output)
    }

    fn too_long(&self) -> String {
        format!("[processor.{}] took longer than {}s", self.name, self.timeout.as_secs_f64())
    }
}

/// UFP, Cura's Ultimaker Format Package: a zip with the gcode and a picture. Cura writes the
/// names with a leading `/`; either is taken. The picture gets a 32x32 copy, as in Moonraker.
fn read_ufp(input: &Path, dir: &Path) -> Result<Output> {
    let file = std::fs::File::open(input).map_err(|e| anyhow::anyhow!("can't open {}: {e}", input.display()))?;
    let mut zip =
        zip::ZipArchive::new(file).map_err(|_| anyhow::anyhow!("it isn't a UFP file: it isn't a zip file"))?;
    let name_of = |zip: &zip::ZipArchive<std::fs::File>, want: &str| {
        zip.file_names().flatten().find(|n| n.trim_start_matches('/') == want).map(|n| n.into_owned())
    };
    let Some(model) = name_of(&zip, UFP_MODEL) else { bail!("it isn't a UFP file: it has no /{UFP_MODEL}") };
    let picture = name_of(&zip, UFP_THUMBNAIL);
    copy_entry(&mut zip, &model, &dir.join("model.gcode"))?;
    let mut output = Output { version: Some(OUTPUT_VERSION), gcode: Some("model.gcode".into()), ..Output::default() };
    if let Some(name) = picture {
        let path = dir.join("picture.png");
        if let Err(e) = copy_entry(&mut zip, &name, &path) {
            tracing::info!("The UFP file's picture can't be read: {e}");
        } else {
            match image::image_dimensions(&path) {
                Ok((width, height)) => {
                    if let Ok((w, h)) = super::metadata::make_miniature(&path, &dir.join("small.png")) {
                        output.thumbnails.push(Thumbnail { file: "small.png".into(), width: w, height: h });
                    }
                    output.thumbnails.push(Thumbnail { file: "picture.png".into(), width, height });
                }
                Err(e) => tracing::info!("The UFP file's picture can't be read: {e}"),
            }
        }
    }
    Ok(output)
}

/// A sliced 3MF, as OrcaSlicer and BambuStudio export a plate: a zip with each sliced plate's
/// gcode at `Metadata/plate_<n>.gcode`, and its pictures at `Metadata/plate_<n>.png` and
/// `Metadata/plate_<n>_small.png`. The other pictures, such as `pick_<n>.png`, aren't of the
/// print. Exactly one plate must be sliced; Orrery's metadata parser reads its metadata.
fn read_sliced_3mf(input: &Path, dir: &Path) -> Result<Output> {
    let file = std::fs::File::open(input).map_err(|e| anyhow::anyhow!("can't open {}: {e}", input.display()))?;
    let mut zip =
        zip::ZipArchive::new(file).map_err(|_| anyhow::anyhow!("it isn't a 3MF file: it isn't a zip file"))?;
    let names: Vec<String> = zip.file_names().flatten().map(|n| n.into_owned()).collect();
    let plate = |n: &str| -> Option<u32> {
        n.trim_start_matches('/').strip_prefix("Metadata/plate_")?.strip_suffix(".gcode")?.parse().ok()
    };
    let mut plates: Vec<(u32, &String)> = names.iter().filter_map(|n| plate(n).map(|p| (p, n))).collect();
    plates.sort();
    let (number, gcode) = match plates.as_slice() {
        [] => bail!("it has no sliced plate: export a plate from the slicer after slicing it"),
        [one] => *one,
        more => bail!("it has {} sliced plates, and Orrery prints one: export one plate", more.len()),
    };
    copy_entry(&mut zip, gcode, &dir.join("model.gcode"))?;
    let mut output = Output { version: Some(OUTPUT_VERSION), gcode: Some("model.gcode".into()), ..Output::default() };
    for (want, file) in [
        (format!("Metadata/plate_{number}_small.png"), "small.png"),
        (format!("Metadata/plate_{number}.png"), "plate.png"),
    ] {
        let Some(entry) = names.iter().find(|n| n.trim_start_matches('/') == want) else { continue };
        if let Err(e) = copy_entry(&mut zip, entry, &dir.join(file)) {
            tracing::info!("The 3MF file's picture {want} can't be read: {e}");
            continue;
        }
        match image::image_dimensions(dir.join(file)) {
            Ok((width, height)) => output.thumbnails.push(Thumbnail { file: file.into(), width, height }),
            Err(e) => tracing::info!("The 3MF file's picture {want} can't be read: {e}"),
        }
    }
    // A 32x32 one for lists, from the largest, as for gcode.
    if let Some(largest) = output.thumbnails.iter().max_by_key(|t| t.width * t.height).cloned()
        && !output.thumbnails.iter().any(|t| t.width <= 32 && t.height <= 32)
        && let Ok((width, height)) = super::metadata::make_miniature(&dir.join(&largest.file), &dir.join("mini.png"))
    {
        output.thumbnails.insert(0, Thumbnail { file: "mini.png".into(), width, height });
    }
    Ok(output)
}

/// PrusaSlicer's binary gcode: the gcode as text, with the metadata as comments, which
/// Orrery's metadata parser reads, and the thumbnails as files. A 32x32 one is made when
/// there's none, as for text gcode, from the one with the most pixels.
fn read_bgcode(input: &Path, dir: &Path) -> Result<Output> {
    let mut thumbnails = super::bgcode::read(input, dir, "model.gcode")?;
    if !thumbnails.iter().any(|t| t.width == 32 && t.height == 32)
        && let Some(largest) = thumbnails.iter().max_by_key(|t| t.width * t.height).cloned()
    {
        match super::metadata::make_miniature(&dir.join(&largest.file), &dir.join("small.png")) {
            Ok((width, height)) => thumbnails.insert(0, Thumbnail { file: "small.png".into(), width, height }),
            Err(e) => tracing::info!("{e}"),
        }
    }
    Ok(Output { version: Some(OUTPUT_VERSION), gcode: Some("model.gcode".into()), thumbnails, ..Output::default() })
}

fn copy_entry(zip: &mut zip::ZipArchive<std::fs::File>, name: &str, dest: &Path) -> Result<()> {
    let shown = name.trim_start_matches('/');
    let entry = zip.by_name(name).map_err(|e| anyhow::anyhow!("can't read /{shown}: {e}"))?;
    let mut limited = entry.take(MAX_ENTRY_SIZE + 1);
    let mut out = std::fs::File::create(dest).map_err(|e| anyhow::anyhow!("can't write {}: {e}", dest.display()))?;
    let mut buf = vec![0; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = limited.read(&mut buf).map_err(|e| anyhow::anyhow!("can't unpack /{shown}: {e}"))?;
        if n == 0 {
            break;
        }
        total += n as u64;
        if total > MAX_ENTRY_SIZE {
            drop(out);
            let _ = std::fs::remove_file(dest);
            bail!("/{shown} is too large (over {MAX_ENTRY_SIZE} bytes)");
        }
        out.write_all(&buf[..n])?;
    }
    out.flush()?;
    Ok(())
}

/// The gcode a processor made for `rel`, in the gcodes folder's cache: `.cache/<rel>.gcode`.
/// Klipper prints it from there.
pub fn cache_name(rel: &str) -> String {
    format!("{CACHE_DIR}/{rel}.gcode")
}

/// The file a name Klipper reports stands for: `.cache/cube.ufp.gcode` is `cube.ufp`,
/// `.cache/cube.gcode.gcode` is `cube.gcode`, and
/// `/home/pi/printer_data/gcodes/.cache/cube.ufp.gcode` is `/home/pi/printer_data/gcodes/cube.ufp`.
/// `None` for a name that isn't in the cache.
pub fn file_for_printed(name: &str, processors: &Processors) -> Option<String> {
    let (before, rest) = if let Some(rest) = name.strip_prefix(&format!("{CACHE_DIR}/")) {
        ("", rest)
    } else {
        let marker = format!("/{CACHE_DIR}/");
        let i = name.find(&marker)?;
        (&name[..=i], &name[i + marker.len()..])
    };
    let file = rest.strip_suffix(".gcode")?;
    (processors.for_path(file).is_some() || super::is_gcode(file)).then(|| format!("{before}{file}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(toml: &str) -> Config {
        let mut c = Config::parse("[server]\n").unwrap();
        c.parse_toml(toml, Path::new("orrery.toml")).unwrap();
        c
    }

    fn processors_from(c: &Config) -> Result<Processors> {
        let compat = crate::compat::MoonrakerCompat::new(c)?;
        let presets = Presets::from_config(c, compat.enabled)?;
        Processors::new(c, &presets)
    }

    fn processors(toml: &str) -> Result<Processors> {
        processors_from(&config(toml))
    }

    fn write_zip(path: &Path, entries: &[(&str, &[u8])]) {
        let mut zip = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
        for (name, data) in entries {
            zip.start_file(*name, zip::write::SimpleFileOptions::default()).unwrap();
            zip.write_all(data).unwrap();
        }
        zip.finish().unwrap();
    }

    fn png(w: u32, h: u32) -> Vec<u8> {
        let mut out = std::io::Cursor::new(Vec::new());
        image::RgbImage::new(w, h).write_to(&mut out, image::ImageFormat::Png).unwrap();
        out.into_inner()
    }

    #[test]
    fn built_ins_are_enabled_and_tables_add_or_change_processors() {
        let p = processors("").unwrap();
        let ufp = p.for_path("dir/Cube.UFP").unwrap();
        assert_eq!(ufp.run, ProcessorCommand::Ufp);
        assert_eq!(ufp.timeout, Duration::from_secs(300));
        assert_eq!(ufp.priority, -100);
        assert_eq!(ufp.postprocess, Postprocess::Always);
        assert!(p.for_path("cube.gcode").is_none());

        let toml = "[processor.ufp]\ntimeout = 60\n\n[processor.bgcode]\nextension = \".BGCODE\"\ncommand = [\"~/bgcode\", \"-q\"]\n";
        let p = processors(toml).unwrap();
        assert_eq!(p.for_path("a.ufp").unwrap().timeout, Duration::from_secs(60));
        assert_eq!(p.for_path("a.ufp").unwrap().priority, -100);
        assert_eq!(p.for_path("a.ufp").unwrap().postprocess, Postprocess::Always);
        assert_eq!(p.for_path("a.bgcode").unwrap().run, ProcessorCommand::Command(vec!["~/bgcode".into(), "-q".into()]));

        let off = processors("[processor.ufp]\nenabled = false\n").unwrap();
        assert!(off.for_path("a.ufp").is_none());

        // The longest extension wins, and a 3MF project that isn't sliced has no processor.
        let p = processors("[processor.project]\nextension = \".3mf\"\ncommand = \"x\"\n").unwrap();
        assert_eq!(p.for_path("dir/Cube.GCODE.3MF").unwrap().name, "gcode_3mf");
        assert_eq!(p.for_path("cube.3mf").unwrap().name, "project");
        assert!(processors("").unwrap().for_path("cube.3mf").is_none());
        assert!(processors("").unwrap().for_path(".gcode.3mf").is_none());
    }

    #[test]
    fn extension_and_command_validation() {
        let err = |t: &str| processors(t).unwrap_err().to_string();
        assert!(err("[processor.x]\nextension = \".x\"\n").contains("command is missing"));
        assert!(err("[processor.x]\n").contains("command is missing"));
        assert!(err("[processor.x]\nextension = \"x\"\ncommand = \"x\"\n").contains("with its dot"));
        assert!(err("[processor.x]\nextension = \".tar..gz\"\ncommand = \"x\"\n").contains("expected a file extension"));
        // Explicit `.gcode` (or other G-code extensions) is normalized to a G-code processor (`extension: None`).
        let gcode_proc = processors("[processor.x]\nextension = \".gcode\"\ncommand = \"x\"\n").unwrap();
        assert_eq!(gcode_proc.list.iter().find(|p| p.name == "x").unwrap().extension, None);
        // Multiple processors may share the same extension and chain in priority order.
        let shared = processors("[processor.x]\nextension = \".ufp\"\ncommand = \"x\"\n").unwrap();
        let x = shared.list.iter().find(|p| p.name == "x").unwrap();
        assert!(shared.applies_to(x, "cube.ufp"));
        assert!(shared.applies_to(shared.for_path("cube.ufp").unwrap(), "cube.ufp"));
        assert!(err("[processor.x]\nextension = \".x\"\ncommand = \"x\"\ntimeout = 0\n").contains("above 0"));
        assert!(err("[processor.x]\nextension = \".x\"\ncommand = 3\n").contains("expected the program"));
        assert!(err("[processor.x]\ncommand = \"x\"\npostprocess = \"bogus\"\n").contains("postprocess"));
    }

    #[test]
    fn processors_are_ordered_by_priority_then_name() {
        let toml = r#"
[processor.zeta]
command = "z"
priority = 10

[processor.beta]
command = ["b", "--flag"]

[processor.alpha]
command = "a"

[processor.first]
command = "f"
priority = -5
postprocess = "print"

[processor.off]
command = "o"
enabled = false
"#;
        let p = processors(toml).unwrap();
        let names: Vec<&str> = p.iter().map(|x| x.name.as_str()).collect();
        assert_eq!(names, ["bgcode", "gcode_3mf", "ufp", "gcode_metadata", "first", "alpha", "beta", "zeta"]);
        assert_eq!(p.list[4].postprocess, Postprocess::Print);
        assert_eq!(p.list[5].postprocess, Postprocess::Always);
    }

    #[test]
    fn postprocess_modes() {
        let toml = r#"
[processor.a]
command = "a"
postprocess = "always"
[processor.b]
command = "b"
postprocess = "manual"
[processor.c]
command = "c"
postprocess = "never"
"#;
        let p = processors(toml).unwrap();
        let by_name = |n: &str| p.iter().find(|x| x.name == n).unwrap();
        assert_eq!(by_name("a").postprocess, Postprocess::Always);
        assert!(by_name("a").postprocess.runs_on_upload());
        assert!(by_name("a").postprocess.runs_on_print());
        assert_eq!(by_name("b").postprocess, Postprocess::Manual);
        assert!(!by_name("b").postprocess.runs_on_upload());
        assert!(!by_name("b").postprocess.runs_on_print());
        assert_eq!(by_name("c").postprocess, Postprocess::Manual);
    }

    #[test]
    fn moonraker_analysis_translates_to_processor_klipper_estimator() {
        let mut c = Config::parse(
            "[analysis]\nplatform: rpi\nenable_auto_analysis: True\nestimator_timeout: 420\nestimator_config: est.json\n",
        )
        .unwrap();
        let p = processors_from(&c).unwrap();
        let est = p.iter().find(|x| x.name == "klipper_estimator").unwrap();
        assert_eq!(est.postprocess, Postprocess::Upload);
        assert_eq!(est.timeout, Duration::from_secs(420));
        assert_eq!(est.extension, None);
        assert_eq!(
            est.run,
            ProcessorCommand::Command(vec![
                "orrery-processor-estimator".into(),
                "--platform".into(),
                "rpi".into(),
                "--config-file".into(),
                "est.json".into(),
            ])
        );

        // Explicit [processor.klipper_estimator] enabled = false suppresses [analysis].
        c.parse_toml("[processor.klipper_estimator]\nenabled = false\n", Path::new("orrery.toml")).unwrap();
        let p = processors_from(&c).unwrap();
        assert!(!p.iter().any(|x| x.name == "klipper_estimator"));

        // [moonraker_compat] enabled = false also suppresses [analysis].
        let mut c2 = Config::parse("[analysis]\nenable_auto_analysis: True\n").unwrap();
        c2.parse_toml("[moonraker_compat]\nenabled = false\n", Path::new("orrery.toml")).unwrap();
        let p2 = processors_from(&c2).unwrap();
        assert!(!p2.iter().any(|x| x.name == "klipper_estimator"));

        let mut c3 = Config::parse("[analysis]\nenable_auto_analysis: True\n").unwrap();
        c3.parse_toml("[moonraker_compat]\nenabled = \"bogus\"\n", Path::new("orrery.toml")).unwrap();
        assert!(processors_from(&c3).is_err());
    }

    #[test]
    fn ufp_gives_the_gcode_and_the_picture() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("cube.ufp");
        let picture = png(64, 48);
        write_zip(&input, &[("/3D/model.gcode", b"G28\n"), ("/Metadata/thumbnail.png", &picture), ("/other", b"x")]);
        let out = tempfile::tempdir().unwrap();
        let output = read_ufp(&input, out.path()).unwrap();
        assert_eq!(output.gcode.as_deref(), Some("model.gcode"));
        assert_eq!(std::fs::read(out.path().join("model.gcode")).unwrap(), b"G28\n");
        assert_eq!(
            output.thumbnails,
            [
                Thumbnail { file: "small.png".into(), width: 32, height: 24 },
                Thumbnail { file: "picture.png".into(), width: 64, height: 48 }
            ]
        );

        // Without the leading slash, and without a picture.
        write_zip(&input, &[("3D/model.gcode", b"G1\n")]);
        let output = read_ufp(&input, out.path()).unwrap();
        assert!(output.thumbnails.is_empty());

        write_zip(&input, &[("/Metadata/thumbnail.png", b"png")]);
        assert!(format!("{:#}", read_ufp(&input, out.path()).unwrap_err()).contains("no /3D/model.gcode"));
        std::fs::write(&input, "G28\n").unwrap();
        assert!(format!("{:#}", read_ufp(&input, out.path()).unwrap_err()).contains("isn't a zip file"));
    }

    #[test]
    fn a_sliced_3mf_gives_its_one_plate() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("cube.gcode.3mf");
        let (big, small) = (png(512, 512), png(128, 128));
        write_zip(
            &input,
            &[
                ("3D/3dmodel.model", b"<model/>"),
                ("Metadata/plate_2.gcode", b"G28\n"),
                ("Metadata/plate_2.gcode.md5", b"X"),
                ("Metadata/plate_2.png", &big),
                ("Metadata/plate_2_small.png", &small),
                ("Metadata/pick_2.png", &big),
            ],
        );
        let out = tempfile::tempdir().unwrap();
        let output = read_sliced_3mf(&input, out.path()).unwrap();
        assert_eq!(std::fs::read(out.path().join("model.gcode")).unwrap(), b"G28\n");
        let sizes: Vec<(u32, u32)> = output.thumbnails.iter().map(|t| (t.width, t.height)).collect();
        assert_eq!(sizes, [(32, 32), (128, 128), (512, 512)]);

        write_zip(&input, &[("Metadata/plate_1.gcode", b"G28\n"), ("Metadata/plate_2.gcode", b"G28\n")]);
        assert!(format!("{:#}", read_sliced_3mf(&input, out.path()).unwrap_err()).contains("2 sliced plates"));
        write_zip(&input, &[("3D/3dmodel.model", b"<model/>")]);
        assert!(format!("{:#}", read_sliced_3mf(&input, out.path()).unwrap_err()).contains("no sliced plate"));
    }

    #[tokio::test]
    async fn format_and_gcode_processors_run_and_validate_output() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("proc");
        orrery_testkit::write_executable(
            &script,
            "#!/bin/sh\ncp \"$1\" \"$2/out.gcode\"\necho '{\"version\": 1, \"gcode\": \"out.gcode\", \"metadata\": {\"slicer\": \"X\"}}'\n",
            0o755,
        );
        let format_proc = Processor {
            name: "x".into(),
            extension: Some(".x".into()),
            run: ProcessorCommand::Command(vec![script.to_string_lossy().into_owned()]),
            timeout: Duration::from_secs(5),
            priority: 0,
            postprocess: Postprocess::Always,
        };
        let file = dir.path().join("cube.x");
        std::fs::write(&file, "G28\n").unwrap();
        let work = WorkDir::new(dir.path()).unwrap();
        let output = format_proc.process(&file, &work, dir.path()).await.unwrap();
        assert_eq!(output.gcode.as_deref(), Some("out.gcode"));
        assert_eq!(output.metadata["slicer"], "X");
        assert_eq!(std::fs::read(work.dir.join("out.gcode")).unwrap(), b"G28\n");

        std::fs::write(&script, "#!/bin/sh\necho \"no good: $(basename $1)\" >&2\nexit 3\n").unwrap();
        assert_eq!(format_proc.process(&file, &work, dir.path()).await.unwrap_err(), "no good: input.x");
        std::fs::write(&script, "#!/bin/sh\necho '{\"metadata\": {}}'\n").unwrap();
        assert!(format_proc.process(&file, &work, dir.path()).await.unwrap_err().contains("no gcode"));
        // A G-code processor (extension = None) may omit gcode.
        let gcode_proc = Processor { extension: None, ..format_proc.clone() };
        assert!(gcode_proc.process(&file, &work, dir.path()).await.is_ok());

        std::fs::write(&script, "#!/bin/sh\necho '{\"gcode\": \"a\", \"extra\": 1}'\n").unwrap();
        assert!(format_proc.process(&file, &work, dir.path()).await.unwrap_err().contains("no result Orrery can read"));
        std::fs::write(&script, "#!/bin/sh\nsleep 5\n").unwrap();
        let quick = Processor { timeout: Duration::from_millis(100), ..format_proc };
        assert!(quick.process(&file, &work, dir.path()).await.unwrap_err().contains("took longer than 0.1s"));
    }

    #[test]
    fn ufp_skips_corrupt_thumbnail_and_keeps_gcode() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("bad-thumb.ufp");
        write_zip(&input, &[("/3D/model.gcode", b"G28\n"), ("/Metadata/thumbnail.png", b"not-a-png")]);
        let out = tempfile::tempdir().unwrap();
        let output = read_ufp(&input, out.path()).unwrap();
        assert_eq!(output.gcode.as_deref(), Some("model.gcode"));
        assert!(output.thumbnails.is_empty());
    }

    #[test]
    fn printed_names_map_back_to_their_files() {
        let p = processors("").unwrap();
        assert_eq!(cache_name("sub/cube.ufp"), ".cache/sub/cube.ufp.gcode");
        assert_eq!(file_for_printed(".cache/sub/cube.ufp.gcode", &p).as_deref(), Some("sub/cube.ufp"));
        assert_eq!(
            file_for_printed("/home/pi/printer_data/gcodes/.cache/cube.ufp.gcode", &p).as_deref(),
            Some("/home/pi/printer_data/gcodes/cube.ufp")
        );
        assert_eq!(file_for_printed("cube.gcode", &p), None);
        assert_eq!(file_for_printed(".cache/cube.gcode", &p), None);
        assert_eq!(file_for_printed(".cache/cube.gcode.gcode", &p).as_deref(), Some("cube.gcode"));
        assert_eq!(
            file_for_printed("/home/pi/printer_data/gcodes/.cache/sub/cube.gcode.gcode", &p).as_deref(),
            Some("/home/pi/printer_data/gcodes/sub/cube.gcode")
        );
        assert_eq!(file_for_printed(".cache/cube.ufp", &p), None);

        let off = processors("[processor.ufp]\nenabled = false\n").unwrap();
        assert_eq!(file_for_printed(".cache/cube.ufp.gcode", &off), None);
    }

    #[tokio::test]
    async fn gcode_metadata_builtin_defaults_override_disable_and_extract() {
        let p = processors("").unwrap();
        let md_proc = p.iter().find(|x| x.name == "gcode_metadata").unwrap();
        assert_eq!(md_proc.extension, None);
        assert_eq!(md_proc.priority, -50);
        assert_eq!(md_proc.postprocess, Postprocess::Always);
        assert!(md_proc.is_gcode_metadata());

        let dir = tempfile::tempdir().unwrap();
        let gcode = dir.path().join("cube.gcode");
        std::fs::write(&gcode, "; generated by PrusaSlicer 2.7.1 on 2026-01-01 at 10:00:00\nG28\n; estimated printing time (normal mode) = 2m 0s\n").unwrap();
        let work = WorkDir::new(dir.path()).unwrap();
        let output = md_proc.process(&gcode, &work, dir.path()).await.unwrap();
        assert_eq!(output.metadata["slicer"], "PrusaSlicer");
        assert_eq!(output.metadata["estimated_time"], 120);

        let custom = processors("[processor.gcode_metadata]\npriority = 10\npostprocess = \"print\"\n").unwrap();
        let md_custom = custom.iter().find(|x| x.name == "gcode_metadata").unwrap();
        assert_eq!(md_custom.priority, 10);
        assert_eq!(md_custom.postprocess, Postprocess::Print);
        assert!(md_custom.is_gcode_metadata());

        let off = processors("[processor.gcode_metadata]\nenabled = false\n").unwrap();
        assert!(!off.iter().any(|x| x.name == "gcode_metadata"));
    }

    #[test]
    fn presets_enable_disable_and_override_processors() {
        // Default: ufp, gcode_3mf, bgcode, gcode_metadata are enabled; klipper_estimator is off.
        let p = processors("").unwrap();
        let names: Vec<&str> = p.iter().map(|x| x.name.as_str()).collect();
        assert_eq!(names, vec!["bgcode", "gcode_3mf", "ufp", "gcode_metadata"]);

        // Disable built-in presets via [presets] and enable klipper_estimator.
        let p2 = processors(
            "[presets]\nufp = false\nbgcode = false\nklipper_estimator = true\n",
        )
        .unwrap();
        let names2: Vec<&str> = p2.iter().map(|x| x.name.as_str()).collect();
        assert_eq!(names2, vec!["gcode_3mf", "gcode_metadata", "klipper_estimator"]);
        let est = p2.iter().find(|x| x.name == "klipper_estimator").unwrap();
        assert_eq!(est.run, ProcessorCommand::Command(vec!["orrery-processor-estimator".into()]));
        assert_eq!(est.priority, 0);
        assert_eq!(est.postprocess, Postprocess::Always);
        assert_eq!(est.timeout, Duration::from_secs(600));

        // [processor.<name>] overrides fields of an enabled preset.
        let p3 = processors(
            "[presets]\nklipper_estimator = true\n[processor.klipper_estimator]\npriority = 5\npostprocess = \"upload\"\ntimeout = 120\n",
        )
        .unwrap();
        let est3 = p3.iter().find(|x| x.name == "klipper_estimator").unwrap();
        assert_eq!(est3.priority, 5);
        assert_eq!(est3.postprocess, Postprocess::Upload);
        assert_eq!(est3.timeout, Duration::from_secs(120));

        // Disabling a preset removes its built-in command; [processor.<name>] without command fails.
        assert!(processors("[presets]\nufp = false\n[processor.ufp]\npriority = 10\n").is_err());

        // Invalid [presets] entries are rejected.
        assert!(processors("[presets]\nbogus = true\n").is_err());
        assert!(processors("[presets]\nufp = \"yes\"\n").is_err());
    }
}
