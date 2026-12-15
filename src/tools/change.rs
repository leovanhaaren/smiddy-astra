use crate::store::hash;
use anyhow::{Result, ensure};
use rustix::fs::{self, AtFlags, Mode, OFlags};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    fs::File,
    io::{Read, Write},
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
};
use tokio::{
    sync::{Mutex, MutexGuard},
    task::spawn_blocking,
};

pub const LIMIT: u64 = 1024 * 1024;
// One queue also covers case-insensitive aliases and overlapping workspaces.
static SERIAL: Mutex<()> = Mutex::const_new(());

pub fn schemas(edit: &str, write: &str) -> [Value; 2] {
    let schema = |name, description, arg: &str, spec: Value| {
        json!({"type":"function","function":{
        "name":name,"description":description,"parameters":{"type":"object","additionalProperties":false,
        "required":["path","sha256",arg],"properties":{"path":{"type":"string"},"sha256":{"type":"string"},(arg):spec}}}})
    };
    [
        schema(
            "edit",
            edit,
            "edits",
            json!({"type":"array","minItems":1,"maxItems":64,"items":{"type":"object","additionalProperties":false,"required":["old","new"],"properties":{"old":{"type":"string","minLength":1},"new":{"type":"string"}}}}),
        ),
        schema("write", write, "content", json!({"type":"string"})),
    ]
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Edit {
    old: String,
    new: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Change {
    path: String,
    sha256: String,
    #[serde(default)]
    edits: Vec<Edit>,
    #[serde(default)]
    content: String,
}
impl Change {
    pub fn parse(name: &str, args: &str) -> Result<Self> {
        let c: Self = serde_json::from_str(args)?;
        let fields: Value = serde_json::from_str(args)?;
        ensure!(fields.as_object().is_some_and(|o| o.len() == 3));
        ensure!(
            !c.path.trim().is_empty()
                && !c.path.contains('\0')
                && c.path.split('/').all(|s| !matches!(s, "" | "." | ".."))
        );
        ensure!(
            (name == "write" && c.sha256 == "absent")
                || (c.sha256.len() == 64
                    && c.sha256
                        .bytes()
                        .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()))
        );
        if name == "edit" {
            ensure!(
                fields["edits"]
                    .as_array()
                    .is_some_and(|a| a.iter().all(Value::is_object))
            );
            ensure!((1..=64).contains(&c.edits.len()) && c.edits.iter().all(|e| !e.old.is_empty()));
        } else {
            ensure!(fields.get("content").is_some());
        }
        Ok(c)
    }
    fn replacement(self, original: &str) -> Result<String> {
        if self.edits.is_empty() {
            return Ok(self.content);
        }
        let mut spans = vec![];
        for edit in self.edits {
            let start = original
                .find(&edit.old)
                .ok_or_else(|| anyhow::anyhow!("no match"))?;
            // rfind catches overlapping occurrences too, e.g. aa in aaa.
            ensure!(original.rfind(&edit.old) == Some(start));
            spans.push((start, start + edit.old.len(), edit.new));
        }
        spans.sort_unstable();
        let mut out = String::new();
        let mut cursor = 0;
        for (start, end, new) in spans {
            ensure!(cursor <= start);
            out.push_str(&original[cursor..start]);
            out.push_str(&new);
            cursor = end;
        }
        out.push_str(&original[cursor..]);
        ensure!(out.len() as u64 <= LIMIT);
        Ok(out)
    }
    pub async fn prepare(self, cwd: &Path, intent: &mut Value) -> Result<Prepared> {
        let guard = SERIAL.lock().await;
        let root = cwd.to_owned();
        let mut info = json!({"expected":self.sha256});
        let (plan, info) = spawn_blocking(move || {
            let plan = self.plan(root, &mut info);
            (plan, info)
        })
        .await?;
        intent["change"] = info.clone();
        Ok(Prepared {
            _guard: guard,
            plan,
            info,
        })
    }
    fn plan(self, root: PathBuf, info: &mut Value) -> Result<Plan> {
        let target = Target {
            root,
            path: self.path.clone(),
        };
        let dir = target.parent()?;
        let (prior, original) = target.snapshot(&dir)?;
        info["prior"] = json!(prior.digest);
        ensure!(prior.digest == self.sha256);
        let content = self.replacement(&original)?;
        info["intended"] = json!(hash(content.as_bytes()));
        Ok(Plan {
            target,
            dir,
            prior,
            content,
        })
    }
}

struct Target {
    root: PathBuf,
    path: String,
}
#[derive(PartialEq)]
struct Snapshot {
    digest: String,
    stamp: Option<Stamp>,
    mode: u32,
}
#[derive(PartialEq)]
struct Stamp(u64, u64, u64, i64, i64);
fn stamp(file: &File) -> Result<Stamp> {
    let m = file.metadata()?;
    Ok(Stamp(m.dev(), m.ino(), m.len(), m.ctime(), m.ctime_nsec()))
}
const OPEN: OFlags = OFlags::RDONLY
    .union(OFlags::CLOEXEC)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::NONBLOCK)
    .union(OFlags::NOCTTY);
impl Target {
    fn parent(&self) -> Result<File> {
        let flags = OPEN | OFlags::DIRECTORY;
        let mut dir = fs::open("/", flags, Mode::empty())?;
        for part in self
            .root
            .iter()
            .skip(1)
            .chain(Path::new(&self.path).parent().unwrap().iter())
        {
            dir = fs::openat(dir, part, flags, Mode::empty())?;
        }
        Ok(dir.into())
    }
    fn name(&self) -> &str {
        self.path.rsplit('/').next().unwrap()
    }
    fn snapshot(&self, dir: &File) -> Result<(Snapshot, String)> {
        let stat = match fs::statat(dir, self.name(), AtFlags::SYMLINK_NOFOLLOW) {
            Err(rustix::io::Errno::NOENT) => {
                return Ok((
                    Snapshot {
                        digest: "absent".into(),
                        stamp: None,
                        mode: 0o600,
                    },
                    String::new(),
                ));
            }
            other => other?,
        };
        ensure!(fs::FileType::from_raw_mode(stat.st_mode) == fs::FileType::RegularFile);
        let file = File::from(fs::openat(dir, self.name(), OPEN, Mode::empty())?);
        let m = file.metadata()?;
        ensure!(m.is_file() && m.nlink() == 1 && m.mode() & 0o7000 == 0 && m.len() <= LIMIT);
        let mut text = String::new();
        let before = stamp(&file)?;
        (&file).take(LIMIT + 1).read_to_string(&mut text)?;
        ensure!(text.len() as u64 <= LIMIT && stamp(&file)? == before);
        Ok((
            Snapshot {
                digest: hash(text.as_bytes()),
                stamp: Some(before),
                mode: m.mode() & 0o777,
            },
            text,
        ))
    }
}
struct Plan {
    target: Target,
    dir: File,
    prior: Snapshot,
    content: String,
}
struct Stage {
    plan: Plan,
    name: String,
    staged: Option<Stamp>,
}
impl Drop for Stage {
    fn drop(&mut self) {
        if !self.name.is_empty() {
            let _ = fs::unlinkat(&self.plan.dir, &self.name, AtFlags::empty());
        }
    }
}
impl Plan {
    fn stage(self) -> Result<Stage> {
        let name = format!(".smiddy-{}", uuid::Uuid::new_v4());
        let mut file = File::from(fs::openat(
            &self.dir,
            &name,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )?);
        let mut stage = Stage {
            plan: self,
            name,
            staged: None,
        };
        let p = &stage.plan;
        file.write_all(p.content.as_bytes())?;
        file.set_permissions(std::fs::Permissions::from_mode(p.prior.mode))?;
        file.sync_all()?;
        stage.staged = Some(stamp(&file)?);
        let current = p.target.parent()?.metadata()?;
        let pinned = p.dir.metadata()?;
        ensure!((current.dev(), current.ino()) == (pinned.dev(), pinned.ino()));
        ensure!(p.target.snapshot(&p.dir)?.0 == p.prior);
        Ok(stage)
    }
}
impl Stage {
    fn publish(&mut self) -> Result<()> {
        let p = &self.plan;
        // The runtime can be busy while the blocking worker returns the checked file.
        let current =
            |name: &str| stamp(&File::from(fs::openat(&p.dir, name, OPEN, Mode::empty())?));
        ensure!(Some(current(&self.name)?) == self.staged);
        if p.prior.digest == "absent" {
            fs::linkat(
                &p.dir,
                &self.name,
                &p.dir,
                p.target.name(),
                AtFlags::empty(),
            )?;
        } else {
            ensure!(Some(current(p.target.name())?) == p.prior.stamp);
            fs::renameat(&p.dir, &self.name, &p.dir, p.target.name())?;
            self.name.clear();
        }
        Ok(())
    }
}
pub struct Prepared {
    _guard: MutexGuard<'static, ()>,
    plan: Result<Plan>,
    info: Value,
}
impl Prepared {
    pub async fn execute(mut self) -> Result<Value> {
        let Ok(plan) = self.plan else {
            self.info["error"] =
                json!("Check path, file type, size, sha256 and unique non-overlapping edits");
            return Ok(self.info);
        };
        let Ok(mut stage) = spawn_blocking(move || plan.stage()).await? else {
            self.info["error"] = json!("Cannot stage change or file changed");
            return Ok(self.info);
        };
        // Publish on the runner, never in a blocking task that could outlive cancellation.
        if stage.publish().is_err() {
            self.info["error"] = json!("Cannot publish change");
            return Ok(self.info);
        }
        let observed = spawn_blocking(move || {
            let target = &stage.plan.target;
            // A create still has the temporary hard link until cleanup.
            if stage.plan.prior.digest == "absent" {
                fs::unlinkat(&stage.plan.dir, &stage.name, AtFlags::empty())?;
                stage.name.clear();
            }
            target.snapshot(&target.parent()?)
        })
        .await??
        .0
        .digest;
        ensure!(self.info["intended"] == observed);
        self.info["observed"] = json!(observed);
        Ok(self.info)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs as disk;

    fn write(expected: &str, content: &str) -> Change {
        Change::parse(
            "write",
            &json!({"path":"file","sha256":expected,"content":content}).to_string(),
        )
        .unwrap()
    }
    #[test]
    fn exact_against_one_original() {
        let args = json!({"path":"file","sha256":hash(b"one two"),"edits":[{"old":"two","new":"one"},{"old":"one","new":"two"}]});
        assert_eq!(
            Change::parse("edit", &args.to_string())
                .unwrap()
                .replacement("one two")
                .unwrap(),
            "two one"
        );
        assert!(Change::parse("write", r#"["file","absent",[],""]"#).is_err());
    }
    #[tokio::test]
    async fn concurrent_preimage_and_external_races() {
        let root = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(uuid::Uuid::new_v4().to_string());
        disk::create_dir(&root).unwrap();
        let path = root.join("file");
        let make = |expected| {
            write(expected, "replacement")
                .plan(root.clone(), &mut json!({}))
                .unwrap()
        };
        let mut create = make("absent").stage().unwrap();
        // A size change is visible even on filesystems with coarse timestamps.
        disk::write(&path, "other").unwrap();
        assert!(create.publish().is_err());
        drop(create);
        let mut overwrite = make(&hash(b"other")).stage().unwrap();
        disk::write(&path, "modified").unwrap();
        assert!(overwrite.publish().is_err());
        drop(overwrite);
        assert_eq!(disk::read(&path).unwrap(), b"modified");
        let cwd = root.as_path();
        let run = |content| async move {
            write(&hash(b"modified"), content)
                .prepare(cwd, &mut json!({}))
                .await
                .unwrap()
                .execute()
                .await
                .unwrap()
        };
        let (a, b) = tokio::join!(run("alpha"), run("beta"));
        assert_ne!(a["error"].is_null(), b["error"].is_null());
        assert_eq!(
            disk::read_to_string(&path).unwrap(),
            if a["error"].is_null() {
                "alpha"
            } else {
                "beta"
            }
        );
        disk::remove_file(path).unwrap();
        disk::remove_dir(root).unwrap();
    }
}
