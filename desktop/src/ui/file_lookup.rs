//! A file reference that is not on this computer, looked for on the linked
//! ones.
//!
//! A timeline names files by path: in a tool card that ran on another
//! computer (its result's `server_id` says which), or in plain prose. Both
//! come from agent output, which untrusted content can steer, so a reference
//! never picks a credential by itself: a named computer is used only when
//! this desktop is paired with it and the session's own Muqun calls ran
//! there. A bare path opens here when it is here; otherwise the computers the
//! session's calls ran on are asked, at once, through their `files.present`
//! policy (`POST /api/mcp/files/present`, the explicit-file read the App uses
//! for another computer's file) with this desktop's own credential for each.
//! One that has it opens it, the viewer naming the computer; two or more are
//! offered to choose from. Other paired computers are asked only when the
//! owner says so ("Look on other computers"), and what that finds is always
//! offered as a choice. A failure says which computers were asked and which
//! could not be.

use muqun_gateway::agents::{AgentPart, TimelineItem};

use super::copy::tr_ref;
use super::UiState;
use crate::config::Language;
use crate::hub::FileProbe;
use crate::model::commands::Command;
use crate::model::tool_view as tv;

/// How many pictures from other computers are remembered before the
/// settled failures are forgotten (and asked again when shown).
const PICTURES_REMEMBERED: usize = 512;
/// Pictures named only in a session's words fetched for it without the
/// owner asking, and their bytes: text an agent was fed cannot make the
/// desktop pull an unbounded number of files. Past either, a row offers
/// "Load picture".
pub(crate) const AUTO_PICTURES: u32 = 24;
pub(crate) const AUTO_PICTURE_BYTES: u64 = 96 * 1024 * 1024;

/// One lookup: the path and each asked computer's answer (`None` while it
/// is still being asked), in the order they are preferred.
#[derive(Debug, Clone)]
pub struct FileLookup {
    pub attempt: u64,
    pub path: String,
    pub line: Option<usize>,
    pub asked: Vec<(String, Option<FileProbe>)>,
    /// Paired computers not asked yet: asked only on the owner's word.
    pub others: Vec<String>,
    /// The owner widened the search to `others`: anything found is a choice.
    pub widened: bool,
}

/// Where a lookup stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Some computers have not answered yet: these.
    Looking(Vec<String>),
    /// Exactly this one has it.
    Open(String),
    /// More than one has it: the owner picks.
    Choose(Vec<String>),
    /// None has it, or none that answered.
    Failed,
}

impl FileLookup {
    pub fn outcome(&self) -> Outcome {
        let pending: Vec<String> = self
            .asked
            .iter()
            .filter(|(_, probe)| probe.is_none())
            .map(|(computer, _)| computer.clone())
            .collect();
        if !pending.is_empty() {
            return Outcome::Looking(pending);
        }
        let mut found: Vec<String> = self
            .asked
            .iter()
            .filter(|(_, probe)| matches!(probe, Some(FileProbe::Found { .. })))
            .map(|(computer, _)| computer.clone())
            .collect();
        match found.len() {
            0 => Outcome::Failed,
            1 if !self.widened => Outcome::Open(found.remove(0)),
            _ => Outcome::Choose(found),
        }
    }

    /// Whether asking again could change the answer: a computer was
    /// unreachable or busy.
    pub fn retryable(&self) -> bool {
        self.asked
            .iter()
            .any(|(_, probe)| matches!(probe, Some(FileProbe::Unreachable | FileProbe::Busy)))
    }
}

/// Which kind of computer a path can only belong to, from its shape. A hint
/// to skip a computer that certainly cannot have it, never proof that one
/// does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Family {
    Mac,
    Linux,
    Windows,
}

pub fn path_family(path: &str) -> Option<Family> {
    let b = path.as_bytes();
    if b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && matches!(b[2], b'\\' | b'/') {
        return Some(Family::Windows);
    }
    if [
        "/Users/",
        "/Volumes/",
        "/Applications/",
        "/Library/",
        "/System/",
    ]
    .iter()
    .any(|root| path.starts_with(root))
    {
        return Some(Family::Mac);
    }
    if ["/home/", "/root/", "/snap/"]
        .iter()
        .any(|root| path.starts_with(root))
    {
        return Some(Family::Linux);
    }
    None
}

/// A fleet manifest's `os` (`std::env::consts::OS` on the gateway).
pub fn os_family(os: &str) -> Option<Family> {
    match os.trim().to_ascii_lowercase().as_str() {
        "macos" | "darwin" | "mac" | "osx" => Some(Family::Mac),
        "linux" => Some(Family::Linux),
        "windows" => Some(Family::Windows),
        _ => None,
    }
}

/// Whether a path names a place on some computer by itself (absolute, `~/`
/// or a drive), so another computer can be asked for it.
pub fn is_rooted(path: &str) -> bool {
    (path.starts_with('/') && !path.starts_with("//"))
        || path.starts_with("~/")
        || path_family(path) == Some(Family::Windows)
}

/// The order to ask in: the computers the session's own calls ran on (most
/// recent first), then every other one this desktop is paired with, leaving
/// out any whose known kind cannot have a path of this shape.
pub fn candidates(
    path: &str,
    touched: &[String],
    paired: &[String],
    os_of: impl Fn(&str) -> Option<Family>,
) -> Vec<String> {
    let family = path_family(path);
    let mut out: Vec<String> = Vec::new();
    for computer in touched.iter().chain(paired) {
        if !paired.contains(computer) || out.contains(computer) {
            continue;
        }
        if let (Some(want), Some(is)) = (family, os_of(computer)) {
            if want != is {
                continue;
            }
        }
        out.push(computer.clone());
    }
    out
}

/// One computer's answer, worded.
pub fn probe_line(language: Language, name: &str, probe: &FileProbe) -> String {
    let template = match probe {
        FileProbe::Found { .. } => "Found on {computers}.",
        FileProbe::Missing => "Not found on {computers}.",
        FileProbe::TooLarge => "On {computers}, but too large to open (over 25 MB).",
        FileProbe::Busy => "{computers} was busy. Try again.",
        FileProbe::Unreachable => "{computers} could not be reached.",
        FileProbe::Unsupported => {
            "{computers} cannot open files for other computers. Update its Muqun Gateway."
        }
        FileProbe::Refused => "{computers} refused this desktop. Pair it again.",
        FileProbe::NotPaired => "{computers} is not paired with this desktop.",
    };
    tr_ref(language, template).replace("{computers}", name)
}

/// What the lookup's notice says, and offers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Summary {
    pub title: String,
    pub detail: String,
    /// Computers to open it from (id, name): the picker.
    pub choices: Vec<(String, String)>,
    pub retry: bool,
    /// Offer to ask the paired computers not asked yet.
    pub widen: bool,
}

impl UiState {
    /// Open a file a timeline card or message names, on the computer it is
    /// on. `origin` is the computer the reference came from (a tool result's
    /// `server_id`) when it says; otherwise the path alone decides.
    pub fn open_timeline_file_on(&mut self, path: &str, origin: Option<&str>) {
        let path = path.trim();
        let path = path.strip_prefix("file://").unwrap_or(path);
        let path = path.strip_prefix("localhost").unwrap_or(path);
        if path.is_empty() {
            return;
        }
        let (bare, line) = super::timeline::split_position(path);
        let session = self.active_session_computer();
        if let Some(origin) = origin.filter(|o| Self::is_remote_computer_id(o) && *o != session) {
            // Agent output names the computer: believed only for one this
            // desktop is paired with and the session's own calls ran on.
            if self.remote_gateway_for(origin).is_some()
                && self.touched_computers().iter().any(|c| c == origin)
            {
                self.file_lookup = None;
                self.open_computer_file_at(origin, bare, line);
                return;
            }
            // Otherwise it is a bare path; one that is here (this computer
            // named itself) opens here, without any credential.
            if let Some(local) = self.local_timeline_path(path) {
                let effective_line = (local.to_string_lossy().as_ref() != path)
                    .then_some(line)
                    .flatten();
                self.open_file_here_at(local.into(), effective_line);
                return;
            }
        }
        if Self::is_remote_computer_id(&session) {
            // The session's computer reads it, relative paths included.
            self.open_file_at(std::path::PathBuf::from(bare), line);
            return;
        }
        match self.local_timeline_path(path) {
            Some(local) => {
                let effective_line = (local.to_string_lossy().as_ref() != path)
                    .then_some(line)
                    .flatten();
                self.open_file_at(local, effective_line);
            }
            None => self.look_elsewhere(path),
        }
    }

    /// Ask the computers the session's calls ran on for `path`, which is
    /// not on this one; the other paired ones wait for the owner's word.
    fn look_elsewhere(&mut self, path: &str) {
        let language = self.cfg.general.language;
        let (bare, line) = super::timeline::split_position(path);
        let file = bare.to_string();
        let (touched, others) = if is_rooted(&file) {
            let paired = self.paired_computers();
            let os = |c: &str| self.known_family(c);
            let ran_on = self.touched_computers();
            let touched: Vec<String> = candidates(&file, &ran_on, &paired, os)
                .into_iter()
                .filter(|c| ran_on.contains(c))
                .collect();
            let others: Vec<String> = candidates(&file, &[], &paired, os)
                .into_iter()
                .filter(|c| !touched.contains(c))
                .collect();
            (touched, others)
        } else {
            (Vec::new(), Vec::new())
        };
        if touched.is_empty() && others.is_empty() {
            self.file_lookup = None;
            self.toast(
                tr_ref(language, "File not found on this computer"),
                Some(path.to_string()),
            );
            return;
        }
        self.start_lookup(file, line, Vec::new(), touched, others, false);
    }

    /// Ask `computers` for `path`, keeping the answers already in `asked`.
    fn start_lookup(
        &mut self,
        path: String,
        line: Option<usize>,
        mut asked: Vec<(String, Option<FileProbe>)>,
        computers: Vec<String>,
        others: Vec<String>,
        widened: bool,
    ) {
        self.file_lookup_attempts += 1;
        let attempt = self.file_lookup_attempts;
        asked.extend(computers.iter().map(|c| (c.clone(), None)));
        self.file_lookup = Some(FileLookup {
            attempt,
            path: path.clone(),
            line,
            asked,
            others,
            widened,
        });
        if !computers.is_empty() {
            self.send(Command::LocateFile {
                attempt,
                path,
                computers,
            });
        }
    }

    /// The owner asked to look on the paired computers not asked yet.
    pub fn widen_lookup(&mut self) {
        if let Some(lookup) = self.file_lookup.take() {
            self.start_lookup(
                lookup.path,
                lookup.line,
                lookup.asked,
                lookup.others,
                Vec::new(),
                true,
            );
        }
    }

    /// One computer answered `Command::LocateFile`.
    pub fn file_probed(&mut self, attempt: u64, computer: &str, probe: FileProbe) {
        let Some(lookup) = self.file_lookup.as_mut().filter(|l| l.attempt == attempt) else {
            return;
        };
        if let Some(slot) = lookup.asked.iter_mut().find(|(c, _)| c == computer) {
            slot.1 = Some(probe);
        }
        if let Outcome::Open(found) = lookup.outcome() {
            let path = lookup.path.clone();
            let line = lookup.line;
            self.file_lookup = None;
            self.open_computer_file_at(&found, &path, line);
        }
    }

    /// The owner picked `computer` from the lookup's choices.
    pub fn open_looked_up(&mut self, computer: &str) {
        if let Some(lookup) = self.file_lookup.take() {
            self.open_computer_file_at(computer, &lookup.path, lookup.line);
        }
    }

    /// Ask the same computers again.
    pub fn retry_lookup(&mut self) {
        if let Some(lookup) = self.file_lookup.take() {
            let computers = lookup.asked.into_iter().map(|(c, _)| c).collect();
            self.start_lookup(
                lookup.path,
                lookup.line,
                Vec::new(),
                computers,
                lookup.others,
                lookup.widened,
            );
        }
    }

    pub fn file_lookup_summary(&self) -> Option<Summary> {
        let lookup = self.file_lookup.as_ref()?;
        let language = self.cfg.general.language;
        let names = |ids: &[String]| {
            ids.iter()
                .map(|id| self.computer_name(id))
                .collect::<Vec<_>>()
                .join(", ")
        };
        Some(match lookup.outcome() {
            Outcome::Looking(pending) => Summary {
                title: tr_ref(language, "Looking on {computers}…")
                    .replace("{computers}", &names(&pending)),
                detail: lookup.path.clone(),
                choices: Vec::new(),
                retry: false,
                widen: false,
            },
            Outcome::Choose(found) => Summary {
                title: tr_ref(language, "Open from which computer?").to_string(),
                detail: format!(
                    "{}\n{}",
                    tr_ref(language, "This file is on more than one computer."),
                    lookup.path
                ),
                choices: found
                    .iter()
                    .map(|id| (id.clone(), self.computer_name(id)))
                    .collect(),
                retry: false,
                widen: false,
            },
            // Opened as it arrives; drawn only for the frame in between.
            Outcome::Open(_) => return None,
            Outcome::Failed => {
                let everywhere_missing = lookup
                    .asked
                    .iter()
                    .all(|(_, p)| matches!(p, Some(FileProbe::Missing)));
                // This computer was checked first, and has no such file.
                let mut missing = vec![self.computer_name("local")];
                let mut lines = Vec::new();
                let mut others: Vec<(&FileProbe, Vec<String>)> = Vec::new();
                for (id, probe) in &lookup.asked {
                    let Some(probe) = probe else { continue };
                    if *probe == FileProbe::Missing {
                        missing.push(self.computer_name(id));
                    } else if let Some((_, ids)) = others.iter_mut().find(|(p, _)| *p == probe) {
                        ids.push(id.clone());
                    } else {
                        others.push((probe, vec![id.clone()]));
                    }
                }
                lines.push(probe_line(
                    language,
                    &missing.join(", "),
                    &FileProbe::Missing,
                ));
                for (probe, ids) in others {
                    lines.push(probe_line(language, &names(&ids), probe));
                }
                lines.push(lookup.path.clone());
                Summary {
                    title: tr_ref(
                        language,
                        if everywhere_missing {
                            "File not found"
                        } else {
                            "Could not open this file"
                        },
                    )
                    .to_string(),
                    detail: lines.join("\n"),
                    choices: Vec::new(),
                    retry: lookup.retryable(),
                    widen: !lookup.widened && !lookup.others.is_empty(),
                }
            }
        })
    }

    /// The paired remote computers this desktop can ask, most likely first:
    /// reachable before not, then by name.
    fn paired_computers(&self) -> Vec<String> {
        let mut ids: Vec<String> = self
            .cfg
            .computers
            .keys()
            .filter(|id| self.remote_gateway_for(id).is_some())
            .cloned()
            .collect();
        let unreachable = |id: &str| self.peer_by_id(id).is_some_and(|p| !p.reachable);
        ids.sort_by_key(|id| (unreachable(id), self.computer_name(id)));
        ids
    }

    /// The session a click in the timeline belongs to: the selected one,
    /// else (the viewer's window has the focus) the session tile's.
    fn lookup_asid(&self) -> Option<&str> {
        self.selected.as_deref().or_else(|| {
            self.tiles
                .iter()
                .filter_map(|t| t.asid.as_deref())
                .find(|asid| self.timelines.contains_key(*asid))
        })
    }

    /// A session's items, newest last.
    fn items_of(&self, asid: Option<&str>) -> &[TimelineItem] {
        asid.and_then(|asid| self.timelines.get(asid))
            .map(|t| t.items.as_slice())
            .unwrap_or_default()
    }

    fn touched_computers(&self) -> Vec<String> {
        self.touched_in(self.lookup_asid())
    }

    /// The computers a session's Muqun calls ran on, most recent first, as
    /// this desktop's computer ids.
    fn touched_in(&self, asid: Option<&str>) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for item in self.items_of(asid).iter().rev() {
            let AgentPart::Tool(call) = &item.part else {
                continue;
            };
            let Some(m) = tv::muqun(call) else { continue };
            // The gateway's record of where the call ran, never the
            // computer's name as the output words it.
            let id = m.server_id.filter(|id| self.cfg.computers.contains_key(id));
            if let Some(id) = id.filter(|id| !out.contains(id)) {
                out.push(id);
            }
        }
        out
    }

    fn known_family(&self, id: &str) -> Option<Family> {
        self.known_family_in(self.lookup_asid(), id)
    }

    /// The kind of computer `id` is, as a session's fleet calls described it.
    fn known_family_in(&self, asid: Option<&str>, id: &str) -> Option<Family> {
        let name = self.computer_name(id);
        self.items_of(asid).iter().rev().find_map(|item| {
            let AgentPart::Tool(call) = &item.part else {
                return None;
            };
            tv::muqun(call)?
                .machines
                .iter()
                .find(|m| m.label.eq_ignore_ascii_case(&name))
                .and_then(|m| os_family(m.os.as_deref()?))
        })
    }

    /// The computers to fetch a picture at `path` (not on this computer) from
    /// automatically, for a row of session `asid`: the one the reference
    /// names when that is believed, else those the session's calls ran on
    /// that could have it. `None`: none may be asked without the owner's
    /// word, though other paired computers could be (empty when there are
    /// none at all).
    pub(crate) fn picture_sources(
        &self,
        asid: &str,
        path: &str,
        origin: Option<&str>,
    ) -> Result<Vec<String>, bool> {
        let touched = self.touched_in(Some(asid));
        if let Some(origin) = origin.filter(|o| touched.iter().any(|c| c == o)) {
            if self.remote_gateway_for(origin).is_some() {
                return Ok(vec![origin.to_string()]);
            }
        }
        let paired = self.paired_computers();
        let ran_on: Vec<String> = candidates(path, &touched, &paired, |c| {
            self.known_family_in(Some(asid), c)
        })
        .into_iter()
        .filter(|c| touched.contains(c))
        .collect();
        if ran_on.is_empty() {
            Err(!paired.is_empty())
        } else {
            Ok(ran_on)
        }
    }

    /// Where a picture from another computer stands, asking for it the
    /// first time a row shows it (rows are built only near the viewport, so
    /// a long session fetches only what is looked at).
    pub(crate) fn picture(
        &self,
        key: &crate::model::media::PictureKey,
        budget: Option<&str>,
    ) -> Option<crate::model::media::Picture> {
        use crate::model::media::Picture;
        let mut pictures = self.pictures.borrow_mut();
        if let Some(known) = pictures.get(key) {
            return Some(known.clone());
        }
        // `budget`: the session whose automatic fetches this one counts
        // against (a picture its words name, not one a gateway presented).
        if let Some(asid) = budget {
            let mut spent = self.picture_budget.borrow_mut();
            let (count, bytes) = spent.entry(asid.to_string()).or_default();
            if *count >= AUTO_PICTURES || *bytes >= AUTO_PICTURE_BYTES {
                return None;
            }
            *count += 1;
            self.picture_owner
                .borrow_mut()
                .insert(key.clone(), asid.to_string());
        }
        if pictures.len() >= PICTURES_REMEMBERED {
            pictures.retain(|_, p| {
                matches!(
                    p,
                    Picture::Loading | Picture::Ready { .. } | Picture::Refused
                )
            });
        }
        pictures.insert(key.clone(), Picture::Loading);
        self.send(Command::LoadComputerPicture(key.clone()));
        Some(Picture::Loading)
    }

    /// The owner asked for a picture past the session's automatic budget.
    pub(crate) fn load_picture(&mut self, key: &crate::model::media::PictureKey) {
        self.picture(key, None);
    }

    /// Ask again for a picture that could not be fetched.
    pub(crate) fn retry_picture(&mut self, key: &crate::model::media::PictureKey) {
        self.pictures.borrow_mut().remove(key);
    }

    /// A `Command::LoadComputerPicture` ended. Only a computer the key asked
    /// may answer for it.
    pub(crate) fn picture_loaded(
        &mut self,
        key: crate::model::media::PictureKey,
        picture: crate::model::media::Picture,
    ) {
        use crate::model::media::Picture;
        let from = match &picture {
            Picture::Ready { computer, .. } | Picture::TooLarge { computer } => Some(computer),
            _ => None,
        };
        if from.is_some_and(|c| !key.computers.contains(c)) {
            return;
        }
        if let (Picture::Ready { file, .. }, Some(asid)) =
            (&picture, self.picture_owner.borrow_mut().remove(&key))
        {
            let size = std::fs::metadata(file).map_or(0, |m| m.len());
            self.picture_budget.borrow_mut().entry(asid).or_default().1 += size;
        }
        let mut pictures = self.pictures.borrow_mut();
        if pictures.contains_key(&key) {
            pictures.insert(key, picture);
        }
    }
}
