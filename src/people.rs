use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, RwLock};

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Person {
    pub id: u64,
    pub name: String,
    #[serde(default)]
    pub named: bool,
    pub cover: PathBuf,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Face {
    person: u64,
    path: PathBuf,
    timestamp: Option<f64>,
    #[serde(default = "pending_embedding")]
    embedding_offset: u64,
    #[serde(default = "embedding_dimensions")]
    embedding_len: u32,
    #[serde(default, skip_serializing)]
    embedding: Vec<f32>,
}

const FACE_INDEX_VERSION: u64 = 3;
const EMBEDDING_DIMENSIONS: u32 = 512;

fn pending_embedding() -> u64 {
    u64::MAX
}

fn embedding_dimensions() -> u32 {
    EMBEDDING_DIMENSIONS
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Index {
    #[serde(default)]
    version: u64,
    #[serde(default)]
    people: Vec<Person>,
    #[serde(default)]
    faces: Vec<Face>,
    #[serde(default)]
    fingerprints: HashMap<PathBuf, (u64, u64)>,
    #[serde(default = "first_person")]
    next_id: u64,
}

impl Default for Index {
    fn default() -> Self {
        Self {
            version: FACE_INDEX_VERSION,
            people: Vec::new(),
            faces: Vec::new(),
            fingerprints: HashMap::new(),
            next_id: first_person(),
        }
    }
}

fn first_person() -> u64 {
    1
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Status {
    pub running: bool,
    pub indexed: usize,
    pub total: usize,
    pub error: Option<String>,
}

static INDEX: RwLock<Option<Index>> = RwLock::new(None);
static STATUS: Mutex<Status> = Mutex::new(Status {
    running: false,
    indexed: 0,
    total: 0,
    error: None,
});
static GENERATION: AtomicU64 = AtomicU64::new(0);
static RUNNING: Mutex<bool> = Mutex::new(false);
static ENABLED: AtomicBool = AtomicBool::new(false);
static NAMES: std::sync::LazyLock<Mutex<HashMap<u64, &'static str>>> =
    std::sync::LazyLock::new(Default::default);

fn index_file() -> Option<PathBuf> {
    Some(
        crate::settings::settings_path()?
            .parent()?
            .join("people-index.json"),
    )
}

fn embeddings_file(index: &Path) -> PathBuf {
    index.with_extension("bin")
}

fn with_index<T>(read: impl FnOnce(&Index) -> T) -> T {
    let mut guard = INDEX.write().unwrap_or_else(|error| error.into_inner());
    if guard.is_none() {
        let path = index_file();
        let loaded = path
            .as_ref()
            .and_then(|path| std::fs::read(path).ok())
            .and_then(|bytes| serde_json::from_slice::<Index>(&bytes).ok());
        let index = match loaded {
            Some(mut index) if index.version == FACE_INDEX_VERSION => {
                if let Some(path) = path.as_ref() {
                    let _ = read_embeddings(&mut index, path);
                }
                index
            }
            Some(mut index) if index.version == 2 => {
                if let Some(path) = path.as_ref() {
                    let _ = std::fs::copy(path, path.with_extension("v2.json"));
                    index.version = FACE_INDEX_VERSION;
                    let _ = persist_index(&mut index, path);
                }
                index
            }
            Some(_) => {
                if let Some(path) = path {
                    let _ = std::fs::copy(&path, path.with_extension("v1.json"));
                }
                Index::default()
            }
            None => Index::default(),
        };
        *guard = Some(index);
    }
    read(guard.as_ref().unwrap())
}

fn read_embeddings(index: &mut Index, path: &Path) -> Result<(), String> {
    use std::io::{Read as _, Seek as _};
    let mut file = std::fs::File::open(embeddings_file(path)).map_err(|error| error.to_string())?;
    for face in &mut index.faces {
        if face.embedding_offset == pending_embedding() {
            continue;
        }
        file.seek(std::io::SeekFrom::Start(face.embedding_offset))
            .map_err(|error| error.to_string())?;
        let mut bytes = vec![0; face.embedding_len as usize * size_of::<f32>()];
        file.read_exact(&mut bytes)
            .map_err(|error| error.to_string())?;
        face.embedding = bytes
            .chunks_exact(size_of::<f32>())
            .map(|bytes| f32::from_le_bytes(bytes.try_into().unwrap()))
            .collect();
    }
    Ok(())
}

fn append_embeddings(index: &mut Index, path: &Path) -> Result<(), String> {
    use std::io::{Seek as _, Write as _};
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(embeddings_file(path))
        .map_err(|error| error.to_string())?;
    let mut offset = file
        .seek(std::io::SeekFrom::End(0))
        .map_err(|error| error.to_string())?;
    for face in &mut index.faces {
        if face.embedding_offset != pending_embedding() {
            continue;
        }
        face.embedding_offset = offset;
        face.embedding_len = face.embedding.len() as u32;
        for value in &face.embedding {
            file.write_all(&value.to_le_bytes())
                .map_err(|error| error.to_string())?;
            offset += size_of::<f32>() as u64;
        }
    }
    Ok(())
}

fn persist_index(index: &mut Index, path: &Path) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    append_embeddings(index, path)?;
    let bytes = serde_json::to_vec(index).map_err(|error| error.to_string())?;
    let partial = path.with_extension("partial.json");
    std::fs::write(&partial, bytes).map_err(|error| error.to_string())?;
    std::fs::rename(partial, path).map_err(|error| error.to_string())
}

fn save() -> Result<(), String> {
    with_index(|_| ());
    let mut guard = INDEX.write().unwrap_or_else(|error| error.into_inner());
    let index = guard.as_mut().ok_or("People index is not loaded")?;
    let path = index_file().ok_or("People index location is unavailable")?;
    persist_index(index, &path)
}

pub fn generation() -> u64 {
    GENERATION.load(Ordering::Relaxed)
}

pub fn index_stats() -> (usize, usize, u64, u64) {
    with_index(|index| {
        let files = index
            .faces
            .iter()
            .map(|face| &face.path)
            .collect::<std::collections::HashSet<_>>()
            .len();
        let memory = index
            .faces
            .iter()
            .map(|face| face.embedding.len() as u64 * size_of::<f32>() as u64)
            .sum();
        let disk = index_file()
            .into_iter()
            .flat_map(|path| [embeddings_file(&path), path])
            .filter_map(|path| std::fs::metadata(path).ok())
            .map(|metadata| metadata.len())
            .sum();
        (index.faces.len(), files, memory, disk)
    })
}

pub fn status() -> Status {
    STATUS
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clone()
}

fn file_counts(index: &Index) -> HashMap<u64, usize> {
    let mut files = HashMap::<u64, std::collections::HashSet<&Path>>::new();
    for face in &index.faces {
        files.entry(face.person).or_default().insert(&face.path);
    }
    files
        .into_iter()
        .map(|(person, paths)| (person, paths.len()))
        .collect()
}

pub fn people() -> Vec<(Person, usize)> {
    with_index(|index| {
        let counts = file_counts(index);
        let mut people: Vec<_> = index
            .people
            .iter()
            .map(|person| {
                let count = counts.get(&person.id).copied().unwrap_or(0);
                (person.clone(), count)
            })
            .collect();
        people.sort_by(|a, b| a.0.name.to_lowercase().cmp(&b.0.name.to_lowercase()));
        people
    })
}

pub fn person(id: u64) -> Option<Person> {
    with_index(|index| index.people.iter().find(|person| person.id == id).cloned())
}

pub fn name(id: u64) -> Option<&'static str> {
    if let Some(name) = NAMES
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .get(&id)
    {
        return Some(*name);
    }
    person(id).map(|person| {
        let name = Box::leak(person.name.into_boxed_str()) as &'static str;
        NAMES
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(id, name);
        name
    })
}

pub fn files(id: u64) -> Vec<PathBuf> {
    with_index(|index| {
        let mut seen = std::collections::HashSet::new();
        index
            .faces
            .iter()
            .filter(|face| face.person == id && seen.insert(face.path.clone()))
            .map(|face| face.path.clone())
            .collect()
    })
}

pub fn thumbnail(path: &Path) -> Option<PathBuf> {
    if is_video(path) {
        match crate::thumbnails::quick_look_preview(path) {
            crate::thumbnails::Preview::Ready(path) => Some(path),
            _ => None,
        }
    } else {
        crate::thumbnails::thumbnail(path)
    }
}

pub fn preview(path: &Path) -> Option<PathBuf> {
    if is_video(path) {
        thumbnail(path)
    } else {
        crate::thumbnails::source(path)
    }
}

pub fn rename(id: u64, name: &str) -> Result<(), String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("A person's name cannot be empty".into());
    }
    let mut guard = INDEX.write().unwrap_or_else(|error| error.into_inner());
    let index = guard.as_mut().ok_or("People index is not loaded")?;
    let person = index
        .people
        .iter_mut()
        .find(|person| person.id == id)
        .ok_or("Person not found")?;
    person.name = name.to_string();
    person.named = true;
    drop(guard);
    NAMES
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .remove(&id);
    save()?;
    GENERATION.fetch_add(1, Ordering::Relaxed);
    Ok(())
}

pub fn merge(source: u64, target: u64) -> Result<(), String> {
    if source == target {
        return Ok(());
    }
    let mut guard = INDEX.write().unwrap_or_else(|error| error.into_inner());
    let index = guard.as_mut().ok_or("People index is not loaded")?;
    if !index.people.iter().any(|person| person.id == target) {
        return Err("Person not found".into());
    }
    for face in &mut index.faces {
        if face.person == source {
            face.person = target;
        }
    }
    index.people.retain(|person| person.id != source);
    drop(guard);
    NAMES
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .remove(&source);
    save()?;
    GENERATION.fetch_add(1, Ordering::Relaxed);
    Ok(())
}

pub fn models_ready(folder: Option<&Path>) -> bool {
    folder.is_some_and(|folder| {
        folder.join("det_10g.onnx").is_file() && folder.join("w600k_r50.onnx").is_file()
    })
}

pub fn configure(enabled: bool, models: Option<PathBuf>) {
    ENABLED.store(enabled, Ordering::Relaxed);
    if enabled {
        start(models);
    }
}

pub fn start(models: Option<PathBuf>) {
    let mut running = RUNNING.lock().unwrap_or_else(|error| error.into_inner());
    if *running {
        return;
    }
    *running = true;
    drop(running);
    fn index(models: Option<PathBuf>) -> file_force_task::TaskFuture<Result<(), String>> {
        Box::pin(async move { index_all(models) })
    }
    let task = file_force_task::Task::new(models, index);
    drop(file_force_task::spawn_result_named(
        "people index",
        "Photos and videos",
        task,
    ));
}

fn set_status(change: impl FnOnce(&mut Status)) {
    let mut status = STATUS.lock().unwrap_or_else(|error| error.into_inner());
    change(&mut status);
}

fn index_all(models: Option<PathBuf>) -> Result<(), String> {
    set_status(|status| {
        status.running = true;
        status.indexed = 0;
        status.error = None;
    });
    let result = index_all_inner(models);
    let error = result.as_ref().err().cloned();
    set_status(|status| {
        status.running = false;
        status.error = error.clone();
    });
    *RUNNING.lock().unwrap_or_else(|error| error.into_inner()) = false;
    GENERATION.fetch_add(1, Ordering::Relaxed);
    files_sdk::host().files_changed();
    result
}

fn index_all_inner(models: Option<PathBuf>) -> Result<(), String> {
    let models = models.ok_or("Choose the folder containing the InsightFace ONNX models")?;
    if !models_ready(Some(&models)) {
        return Err("Expected det_10g.onnx and w600k_r50.onnx in the models folder".into());
    }
    let engine = file_force_task::spawn_result_named(
        "people models",
        models.display().to_string(),
        file_force_task::synchronous(models.clone(), |folder| FaceEngine::new(&folder))
            .background(false),
    )
    .wait()?;
    let engine = std::sync::Arc::new(std::sync::Mutex::new(engine));
    let mut paths = media_files(files_ext_smart_folders::SmartFolder::Photos);
    paths.extend(media_files(files_ext_smart_folders::SmartFolder::Videos));
    paths.sort();
    paths.dedup();
    paths.retain(|path| !indexed(path));
    set_status(|status| status.total = paths.len());
    let total = paths.len();
    let saved = std::sync::Arc::new(AtomicUsize::new(0));
    let input = paths
        .into_iter()
        .map(|path| (engine.clone(), path, saved.clone()))
        .collect();
    drop(
        file_force_task::spawn_bulk_result_named(
            "people files",
            format!("{total} photos and videos"),
            file_force_task::BulkTask::new(input, index_path).background(false),
        )
        .wait(),
    );
    save()
}

fn index_path(
    (engine, path, saved): (SharedEngine, PathBuf, std::sync::Arc<AtomicUsize>),
) -> file_force_task::TaskFuture<Result<(), String>> {
    Box::pin(async move {
        let result = {
            let mut engine = engine.lock().unwrap_or_else(|error| error.into_inner());
            if is_video(&path) {
                index_video_inner(&mut engine, &path)
            } else {
                image::open(&path)
                    .map_err(|error| error.to_string())
                    .and_then(|image| index_image_work(&mut engine, &path, &image, None))
            }
        };
        if result.is_ok() {
            mark_indexed(&path);
            if saved.fetch_add(1, Ordering::Relaxed) % 50 == 49 {
                let _ = save();
            }
        }
        set_status(|status| status.indexed += 1);
        GENERATION.fetch_add(1, Ordering::Relaxed);
        if crate::power::power_saving() {
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        result
    })
}

fn media_files(folder: files_ext_smart_folders::SmartFolder) -> Vec<PathBuf> {
    let mut paths = files_ext_smart_folders::files(folder);
    while files_ext_smart_folders::is_loading(folder) {
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    if paths.is_empty() {
        paths = files_ext_smart_folders::files(folder);
    }
    paths
}

fn indexed(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    let modified = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    with_index(|index| index.fingerprints.get(path) == Some(&(metadata.len(), modified)))
}

fn mark_indexed(path: &Path) {
    let Ok(metadata) = std::fs::metadata(path) else {
        return;
    };
    let modified = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    let mut guard = INDEX.write().unwrap_or_else(|error| error.into_inner());
    if let Some(index) = guard.as_mut() {
        index
            .fingerprints
            .insert(path.to_path_buf(), (metadata.len(), modified));
    }
}

pub fn is_video(path: &Path) -> bool {
    path.extension()
        .map(|extension| extension.to_string_lossy().to_lowercase())
        .is_some_and(|extension| {
            matches!(
                extension.as_str(),
                "mp4" | "mov" | "m4v" | "webm" | "mkv" | "avi"
            )
        })
}

type SharedEngine = std::sync::Arc<std::sync::Mutex<FaceEngine>>;

fn index_video_inner(engine: &mut FaceEngine, path: &Path) -> Result<(), String> {
    let folder = std::env::temp_dir().join(format!(
        "file-force-people-{}-{}",
        std::process::id(),
        GENERATION.load(Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&folder).map_err(|error| error.to_string())?;
    let output = std::process::Command::new("ffmpeg")
        .args(["-v", "error", "-i"])
        .arg(path)
        .args(["-vf", "fps=1/30,scale=640:-2", "-frames:v", "40"])
        .arg(folder.join("%04d.png"))
        .output()
        .map_err(|error| format!("Video indexing needs ffmpeg: {error}"))?;
    if !output.status.success() {
        let _ = std::fs::remove_dir_all(&folder);
        return Err(String::from_utf8_lossy(&output.stderr).trim().to_string());
    }
    let mut frames: Vec<_> = std::fs::read_dir(&folder)
        .map_err(|error| error.to_string())?
        .flatten()
        .map(|entry| entry.path())
        .collect();
    frames.sort();
    for (index, frame) in frames.iter().enumerate() {
        let image = image::open(frame).map_err(|error| error.to_string())?;
        index_image_work(engine, path, &image, Some((index * 30) as f64))?;
    }
    let _ = std::fs::remove_dir_all(&folder);
    Ok(())
}

fn index_image_work(
    engine: &mut FaceEngine,
    path: &Path,
    image: &image::DynamicImage,
    timestamp: Option<f64>,
) -> Result<(), String> {
    engine.embeddings(image).map(|embeddings| {
        for embedding in embeddings {
            add_face(path, timestamp, embedding);
        }
    })
}

fn add_face(path: &Path, timestamp: Option<f64>, embedding: Vec<f32>) {
    let mut guard = INDEX.write().unwrap_or_else(|error| error.into_inner());
    let Some(index) = guard.as_mut() else {
        return;
    };
    let mut best = None;
    for person in &index.people {
        let centroid = centroid(index, person.id);
        let similarity = cosine(&centroid, &embedding);
        if best.as_ref().is_none_or(|(_, score)| similarity > *score) {
            best = Some((person.id, similarity));
        }
    }
    let person = match best {
        Some((id, similarity)) if similarity >= 0.38 => id,
        _ => {
            let id = index.next_id.max(1);
            index.next_id = id + 1;
            index.people.push(Person {
                id,
                name: format!("Person {id}"),
                named: false,
                cover: path.to_path_buf(),
            });
            id
        }
    };
    index.faces.push(Face {
        person,
        path: path.to_path_buf(),
        timestamp,
        embedding_offset: pending_embedding(),
        embedding_len: embedding.len() as u32,
        embedding,
    });
}

fn centroid(index: &Index, person: u64) -> Vec<f32> {
    let mut result = vec![0.0; 512];
    let mut count = 0.0;
    for face in index.faces.iter().filter(|face| face.person == person) {
        if result.len() != face.embedding.len() {
            result.resize(face.embedding.len(), 0.0);
        }
        for (sum, value) in result.iter_mut().zip(&face.embedding) {
            *sum += value;
        }
        count += 1.0;
    }
    if count > 0.0 {
        for value in &mut result {
            *value /= count;
        }
    }
    normalize(result)
}

fn cosine(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(a, b)| a * b).sum()
}

fn normalize(mut values: Vec<f32>) -> Vec<f32> {
    let norm = values.iter().map(|value| value * value).sum::<f32>().sqrt();
    if norm > f32::EPSILON {
        for value in &mut values {
            *value /= norm;
        }
    }
    values
}

pub struct PeopleSearch;

impl crate::search::DeepSearch for PeopleSearch {
    fn search(&self, _: &Path, query: &crate::model::SearchQuery) -> Vec<crate::model::Entry> {
        if !ENABLED.load(Ordering::Relaxed) {
            return Vec::new();
        }
        let text = query.text.trim().to_lowercase();
        if text.is_empty() {
            return Vec::new();
        }
        with_index(|index| {
            let people: Vec<_> = index
                .people
                .iter()
                .filter(|person| person.named && mentions_name(&text, &person.name))
                .collect();
            let mut paths = Vec::new();
            for face in &index.faces {
                if people.iter().any(|person| person.id == face.person) {
                    paths.push(face.path.clone());
                }
            }
            paths.sort();
            paths.dedup();
            paths
                .into_iter()
                .filter_map(|path| crate::model::entry_at(&path))
                .filter(|entry| query.matches(entry))
                .collect()
        })
    }
}

fn mentions_name(query: &str, name: &str) -> bool {
    let words = |text: &str| {
        format!(
            " {} ",
            text.chars()
                .map(|character| if character.is_alphanumeric() {
                    character.to_lowercase().next().unwrap_or(character)
                } else {
                    ' '
                })
                .collect::<String>()
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
        )
    };
    words(query).contains(&words(name))
}

struct Detection {
    bounds: [f32; 4],
    landmarks: [[f32; 2]; 5],
    score: f32,
}

struct FaceEngine {
    _environment: ort::environment::Environment,
    detector: ort::session::Session,
    recognizer: ort::session::Session,
}

impl FaceEngine {
    fn new(folder: &Path) -> Result<Self, String> {
        let environment = ort::init().build().map_err(|error| error.to_string())?;
        Ok(Self {
            detector: ort::session::Session::builder(&environment)
                .map_err(|error| error.to_string())?
                .commit_from_file(folder.join("det_10g.onnx"))
                .map_err(|error| error.to_string())?,
            recognizer: ort::session::Session::builder(&environment)
                .map_err(|error| error.to_string())?
                .commit_from_file(folder.join("w600k_r50.onnx"))
                .map_err(|error| error.to_string())?,
            _environment: environment,
        })
    }

    fn embeddings(&mut self, image: &image::DynamicImage) -> Result<Vec<Vec<f32>>, String> {
        let original = image.to_rgb8();
        let resized =
            image::imageops::resize(&original, 640, 640, image::imageops::FilterType::Triangle);
        let input = ndarray::Array4::from_shape_fn((1, 3, 640, 640), |(_, channel, y, x)| {
            resized.get_pixel(x as u32, y as u32)[2 - channel] as f32
        });
        let input_name = self.detector.inputs()[0].name().to_owned();
        let outputs = self
            .detector
            .run(ort::inputs![input_name.as_str() => ort::value::Value::from_array(input).map_err(|error| error.to_string())?])
            .map_err(|error| error.to_string())?;
        let mut tensors = Vec::new();
        for (_, value) in outputs.iter() {
            let (shape, values) = value
                .try_extract_tensor::<f32>()
                .map_err(|error| error.to_string())?;
            tensors.push((shape.iter().copied().collect::<Vec<_>>(), values.to_vec()));
        }
        if tensors.len() < 9 {
            return Err("SCRFD returned fewer than nine output tensors".into());
        }
        let mut detections = Vec::new();
        for (level, stride) in [8.0_f32, 16.0, 32.0].into_iter().enumerate() {
            let scores = &tensors[level].1;
            let boxes = &tensors[level + 3].1;
            let landmarks = &tensors[level + 6].1;
            for (anchor, score) in scores.iter().copied().enumerate() {
                if score < 0.70 {
                    continue;
                }
                let values = &boxes[anchor * 4..anchor * 4 + 4];
                let side = (scores.len() as f32 / 2.0).sqrt() as usize;
                let (x, y) = anchor_center(anchor, side, stride);
                let scale_x = original.width() as f32 / 640.0;
                let scale_y = original.height() as f32 / 640.0;
                let points = &landmarks[anchor * 10..anchor * 10 + 10];
                let mut decoded_landmarks = [[0.0; 2]; 5];
                for (point, decoded) in points.chunks_exact(2).zip(&mut decoded_landmarks) {
                    *decoded = [
                        (x + point[0] * stride) * scale_x,
                        (y + point[1] * stride) * scale_y,
                    ];
                }
                detections.push(Detection {
                    bounds: [
                        ((x - values[0] * stride) * scale_x).max(0.0),
                        ((y - values[1] * stride) * scale_y).max(0.0),
                        ((x + values[2] * stride) * scale_x).min(original.width() as f32),
                        ((y + values[3] * stride) * scale_y).min(original.height() as f32),
                    ],
                    landmarks: decoded_landmarks,
                    score,
                });
            }
        }
        detections.sort_by(|a, b| b.score.total_cmp(&a.score));
        let mut kept: Vec<Detection> = Vec::new();
        for detection in detections {
            if kept
                .iter()
                .all(|other| iou(&detection.bounds, &other.bounds) < 0.4)
            {
                kept.push(detection);
            }
        }
        let input_name = self.recognizer.inputs()[0].name().to_owned();
        let mut embeddings = Vec::new();
        for detection in kept.into_iter().take(16) {
            let [left, top, right, bottom] = detection.bounds;
            if right - left < 20.0 || bottom - top < 20.0 {
                continue;
            }
            let face = aligned_face(&original, &detection);
            let input = ndarray::Array4::from_shape_fn((1, 3, 112, 112), |(_, channel, y, x)| {
                (face.get_pixel(x as u32, y as u32)[2 - channel] as f32 - 127.5) / 127.5
            });
            let outputs = self
                .recognizer
                .run(ort::inputs![input_name.as_str() => ort::value::Value::from_array(input).map_err(|error| error.to_string())?])
                .map_err(|error| error.to_string())?;
            let (_, value) = outputs
                .iter()
                .next()
                .ok_or("ArcFace returned no embedding")?;
            let (_, values) = value
                .try_extract_tensor::<f32>()
                .map_err(|error| error.to_string())?;
            embeddings.push(normalize(values.to_vec()));
        }
        Ok(embeddings)
    }
}

fn aligned_face(image: &image::RgbImage, detection: &Detection) -> image::RgbImage {
    const REFERENCE: [[f32; 2]; 5] = [
        [38.2946, 51.6963],
        [73.5318, 51.5014],
        [56.0252, 71.7366],
        [41.5493, 92.3655],
        [70.7299, 92.2041],
    ];
    let [a, b, tx, ty] = similarity_transform(detection.landmarks, REFERENCE);
    let determinant = a * a + b * b;
    if determinant < f32::EPSILON || ![a, b, tx, ty].into_iter().all(f32::is_finite) {
        let [left, top, right, bottom] = detection.bounds;
        let face = image::imageops::crop_imm(
            image,
            left as u32,
            top as u32,
            (right - left) as u32,
            (bottom - top) as u32,
        )
        .to_image();
        return image::imageops::resize(&face, 112, 112, image::imageops::FilterType::Triangle);
    }
    image::RgbImage::from_fn(112, 112, |x, y| {
        let x = x as f32;
        let y = y as f32;
        let dx = x - tx;
        let dy = y - ty;
        let source_x = (a * dx + b * dy) / determinant;
        let source_y = (-b * dx + a * dy) / determinant;
        bilinear(image, source_x, source_y)
    })
}

fn similarity_transform(source: [[f32; 2]; 5], target: [[f32; 2]; 5]) -> [f32; 4] {
    let mean = |points: &[[f32; 2]; 5]| {
        points.iter().fold([0.0; 2], |mut sum, point| {
            sum[0] += point[0] / points.len() as f32;
            sum[1] += point[1] / points.len() as f32;
            sum
        })
    };
    let source_mean = mean(&source);
    let target_mean = mean(&target);
    let mut a = 0.0;
    let mut b = 0.0;
    let mut norm = 0.0;
    for (source, target) in source.iter().zip(target.iter()) {
        let sx = source[0] - source_mean[0];
        let sy = source[1] - source_mean[1];
        let tx = target[0] - target_mean[0];
        let ty = target[1] - target_mean[1];
        a += tx * sx + ty * sy;
        b += ty * sx - tx * sy;
        norm += sx * sx + sy * sy;
    }
    if norm < f32::EPSILON {
        return [0.0; 4];
    }
    a /= norm;
    b /= norm;
    [
        a,
        b,
        target_mean[0] - a * source_mean[0] + b * source_mean[1],
        target_mean[1] - b * source_mean[0] - a * source_mean[1],
    ]
}

fn bilinear(image: &image::RgbImage, x: f32, y: f32) -> image::Rgb<u8> {
    let x = x.clamp(0.0, image.width().saturating_sub(1) as f32);
    let y = y.clamp(0.0, image.height().saturating_sub(1) as f32);
    let left = x.floor() as u32;
    let top = y.floor() as u32;
    let right = (left + 1).min(image.width() - 1);
    let bottom = (top + 1).min(image.height() - 1);
    let fx = x - left as f32;
    let fy = y - top as f32;
    let mut output = [0; 3];
    for (channel, value) in output.iter_mut().enumerate() {
        let upper = image.get_pixel(left, top)[channel] as f32 * (1.0 - fx)
            + image.get_pixel(right, top)[channel] as f32 * fx;
        let lower = image.get_pixel(left, bottom)[channel] as f32 * (1.0 - fx)
            + image.get_pixel(right, bottom)[channel] as f32 * fx;
        *value = (upper * (1.0 - fy) + lower * fy).round() as u8;
    }
    image::Rgb(output)
}

fn anchor_center(anchor: usize, side: usize, stride: f32) -> (f32, f32) {
    let cell = anchor / 2;
    ((cell % side) as f32 * stride, (cell / side) as f32 * stride)
}

fn iou(a: &[f32; 4], b: &[f32; 4]) -> f32 {
    let width = (a[2].min(b[2]) - a[0].max(b[0])).max(0.0);
    let height = (a[3].min(b[3]) - a[1].max(b[1])).max(0.0);
    let intersection = width * height;
    let area_a = (a[2] - a[0]) * (a[3] - a[1]);
    let area_b = (b[2] - b[0]) * (b[3] - b[1]);
    intersection / (area_a + area_b - intersection).max(f32::EPSILON)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embeddings_are_appended_outside_json_and_loaded_back() {
        let folder =
            std::env::temp_dir().join(format!("file-force-people-storage-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(&folder).unwrap();
        let path = folder.join("people-index.json");
        let face = |person, value| Face {
            person,
            path: PathBuf::from(format!("{person}.jpg")),
            timestamp: None,
            embedding_offset: pending_embedding(),
            embedding_len: 2,
            embedding: vec![value, value + 1.0],
        };
        let mut index = Index {
            faces: vec![face(1, 2.0)],
            ..Index::default()
        };
        persist_index(&mut index, &path).unwrap();
        index.faces.push(face(2, 4.0));
        persist_index(&mut index, &path).unwrap();
        let json = std::fs::read(&path).unwrap();
        assert!(!String::from_utf8_lossy(&json).contains("\"embedding\":"));
        let mut loaded: Index = serde_json::from_slice(&json).unwrap();
        read_embeddings(&mut loaded, &path).unwrap();
        assert_eq!(loaded.faces[0].embedding, vec![2.0, 3.0]);
        assert_eq!(loaded.faces[1].embedding, vec![4.0, 5.0]);
        assert_eq!(std::fs::metadata(embeddings_file(&path)).unwrap().len(), 16);
        let _ = std::fs::remove_dir_all(folder);
    }

    #[test]
    fn file_counts_deduplicate_faces_per_person() {
        let face = |person, path| Face {
            person,
            path: PathBuf::from(path),
            timestamp: None,
            embedding_offset: pending_embedding(),
            embedding_len: 0,
            embedding: Vec::new(),
        };
        let index = Index {
            faces: vec![
                face(1, "same.jpg"),
                face(1, "same.jpg"),
                face(1, "other.jpg"),
                face(2, "same.jpg"),
            ],
            ..Index::default()
        };
        let counts = file_counts(&index);
        assert_eq!(counts.get(&1), Some(&2));
        assert_eq!(counts.get(&2), Some(&1));
        assert_eq!(counts.get(&3), None);
    }

    #[test]
    fn scrfd_anchors_share_a_cell_without_sharing_coordinates() {
        assert_eq!(anchor_center(0, 80, 8.0), (0.0, 0.0));
        assert_eq!(anchor_center(1, 80, 8.0), (0.0, 0.0));
        assert_eq!(anchor_center(2, 80, 8.0), (8.0, 0.0));
        assert_eq!(anchor_center(160, 80, 8.0), (0.0, 8.0));
    }

    #[test]
    fn alignment_recovers_rotation_scale_and_translation() {
        let source = [[0.0, 0.0], [2.0, 0.0], [0.0, 2.0], [3.0, 1.0], [1.0, 3.0]];
        let target = source.map(|[x, y]| [2.0 * x - 0.5 * y + 10.0, 0.5 * x + 2.0 * y - 4.0]);
        let [a, b, tx, ty] = similarity_transform(source, target);
        assert!((a - 2.0).abs() < 0.0001);
        assert!((b - 0.5).abs() < 0.0001);
        assert!((tx - 10.0).abs() < 0.0001);
        assert!((ty + 4.0).abs() < 0.0001);
    }

    #[test]
    fn cosine_finds_the_same_direction() {
        assert!(cosine(&normalize(vec![1.0, 2.0]), &normalize(vec![2.0, 4.0])) > 0.999);
        assert!(cosine(&[1.0, 0.0], &[0.0, 1.0]).abs() < 0.001);
    }

    #[test]
    fn names_match_whole_words_not_substrings() {
        assert!(mentions_name("photos of me", "me"));
        assert!(mentions_name("фото для Анна", "Анна"));
        assert!(!mentions_name("documents", "me"));
        assert!(mentions_name("photos of anna smith", "Anna Smith"));
    }

    #[test]
    fn model_folder_is_explicitly_checked() {
        assert!(!models_ready(None));
        assert!(!models_ready(Some(Path::new("/missing"))));
    }
}
