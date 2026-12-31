//! One local inference thread per process. Only empty reservations wait in
//! the queue. Text moves to the owner over a one-use channel after admission.
//! KV state is constructed and destroyed by the scorer inside a single call.
use super::{Duration, Instant, Scores, ScoringSettings};
use jcode_context_scorer::{Device, Error, Model};
use std::{
    fs::File,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::SystemTime,
};

const QUEUED: usize = 3;
const POLL: Duration = Duration::from_millis(20);
type Answer = Result<Scores, &'static str>;

struct Ticket {
    deadline: Instant,
    ready: mpsc::Sender<()>,
    handoff: mpsc::Receiver<Job>,
}

struct Job {
    settings: ScoringSettings,
    cancel: Arc<AtomicBool>,
    response: mpsc::Sender<Answer>,
    started: Instant,
    question: String,
    context: String,
    items: Vec<String>,
}

#[derive(Eq, PartialEq)]
struct Source {
    revision: String,
    files: Vec<(u64, SystemTime, u64)>,
}

impl Source {
    fn inspect(settings: &ScoringSettings) -> Result<Self, &'static str> {
        let dir = settings.directory.as_ref().ok_or("no_checkpoint")?;
        if settings.device == "unsupported" {
            return Err("device_unavailable");
        }
        let mut files = Vec::new();
        for name in ["config.json", "tokenizer.json", "model.safetensors"] {
            let path = dir.join(name);
            let meta = path
                .symlink_metadata()
                .map_err(|_| "checkpoint_unavailable")?;
            if !meta.is_file() {
                return Err("checkpoint_unavailable");
            }
            let fd = File::open(&path).map_err(|_| "checkpoint_denied")?;
            let meta = fd.metadata().map_err(|_| "checkpoint_unavailable")?;
            #[cfg(unix)]
            let identity = {
                use std::os::unix::fs::MetadataExt;
                meta.ino()
            };
            #[cfg(not(unix))]
            let identity = 0;
            files.push((
                meta.len(),
                meta.modified().map_err(|_| "checkpoint_unavailable")?,
                identity,
            ));
        }
        Ok(Self {
            revision: settings.revision(),
            files,
        })
    }
}

struct Loaded {
    source: Source,
    model: Model,
}

fn reason(error: Error) -> &'static str {
    match error {
        Error::Checkpoint(_) => "invalid_checkpoint",
        Error::DeviceUnavailable => "device_unavailable",
        Error::InvalidInput(_) => "invalid_input",
        Error::Limit(_) => "source_limit",
        Error::Cancelled => "cancelled",
        Error::Timeout => "timeout",
        Error::InvalidOutput => "invalid_scores",
        Error::Inference(_) => "inference_failed",
    }
}

fn evaluate(job: &Job, cache: &mut Option<Loaded>) -> Answer {
    let queue_ms = job.started.elapsed().as_millis() as u64;
    let cancelled = || job.cancel.load(Ordering::Acquire);
    if cancelled() {
        return Err("cancelled");
    }
    let source = Source::inspect(&job.settings)?;
    let mut load_ms = 0;
    if !cache.as_ref().is_some_and(|c| c.source == source) {
        // Drop the old model first. Never keep two weight sets during a switch.
        *cache = None;
        let device = match job.settings.device {
            "cpu" => Device::Cpu,
            "metal" => Device::Metal,
            _ => return Err("device_unavailable"),
        };
        let profile = crate::perf::profile();
        if profile.total_memory_mb.is_some_and(|n| n < 12_288)
            || crate::perf::current_available_memory_mb().is_some_and(|n| n < 10240)
        {
            return Err("memory_limit");
        }
        let start = Instant::now();
        let model = Model::load(
            job.settings.directory.as_deref().ok_or("no_checkpoint")?,
            device,
        )
        .map_err(reason)?;
        if Source::inspect(&job.settings)? != source {
            return Err("checkpoint_changed");
        }
        load_ms = start.elapsed().as_millis() as u64;
        *cache = Some(Loaded { source, model });
    }
    let loaded = cache.as_ref().ok_or("model_unavailable")?;
    let items: Vec<_> = job.items.iter().map(String::as_str).collect();
    let score = |question: &str| {
        let remaining = job.settings.timeout().saturating_sub(job.started.elapsed());
        loaded
            .model
            .score_with_timeout(&job.context, &items, &[question], remaining, &cancelled)
    };
    let (mut answer, question_trimmed) = match score(&job.question) {
        Err(Error::Limit("question tokens")) if job.question.len() > 112 => {
            let end = job.question.floor_char_boundary(112);
            (score(&job.question[..end]).map_err(reason)?, true)
        }
        other => (other.map_err(reason)?, false),
    };
    if cancelled() {
        return Err("cancelled");
    }
    if Source::inspect(&job.settings)? != loaded.source {
        *cache = None;
        return Err("checkpoint_changed");
    }
    if answer.scores.len() != 1 {
        return Err("invalid_scores");
    }
    let timings = answer.timings;
    Ok(Scores {
        scores: answer.scores.pop().ok_or("invalid_scores")?,
        queue_ms,
        load_ms,
        elapsed_ms: job.started.elapsed().as_millis() as u64,
        tokenize_ns: timings.tokenize.as_nanos() as u64,
        prefill_ns: timings.prefill.as_nanos() as u64,
        evaluate_ns: timings.score.as_nanos() as u64,
        reduce_ns: timings.reduce.as_nanos() as u64,
        windows: timings.windows,
        tokens: timings.prefill_tokens + timings.question_tokens,
        question_trimmed,
    })
}

fn serve(queue: mpsc::Receiver<Ticket>) {
    let mut cache = None;
    for ticket in queue {
        if ticket.deadline <= Instant::now() || ticket.ready.send(()).is_err() {
            continue;
        }
        let Ok(job) = ticket
            .handoff
            .recv_timeout(ticket.deadline.saturating_duration_since(Instant::now()))
        else {
            continue;
        };
        let reply = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            evaluate(&job, &mut cache)
        })) {
            Ok(result) => result,
            Err(_) => {
                cache = None;
                Err("engine_unavailable")
            }
        };
        if job.response.send(reply).is_err() {
            // The caller cancelled or timed out. Its result has no other recipient.
            continue;
        }
    }
}

fn owner() -> Result<&'static mpsc::SyncSender<Ticket>, &'static str> {
    static OWNER: OnceLock<Option<mpsc::SyncSender<Ticket>>> = OnceLock::new();
    OWNER
        .get_or_init(|| {
            let (tx, rx) = mpsc::sync_channel(QUEUED);
            match std::thread::Builder::new()
                .name("context-scorer".into())
                .spawn(move || serve(rx))
            {
                Ok(_) => Some(tx),
                Err(_) => None,
            }
        })
        .as_ref()
        .ok_or("engine_unavailable")
}

fn wait<T>(
    receiver: mpsc::Receiver<T>,
    deadline: Instant,
    stopped: &(dyn Fn() -> bool + Sync),
) -> Result<T, &'static str> {
    loop {
        if stopped() {
            return Err("cancelled");
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err("timeout");
        }
        match receiver.recv_timeout(left.min(POLL)) {
            Ok(value) => return Ok(value),
            Err(mpsc::RecvTimeoutError::Disconnected) => return Err("engine_unavailable"),
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
        }
    }
}

pub(super) fn submit(
    started: Instant,
    settings: &ScoringSettings,
    context: &str,
    items: &[&str],
    question: &str,
    stopped: &(dyn Fn() -> bool + Sync),
    queue: &super::QueueTime,
) -> Answer {
    let deadline = started + settings.timeout();
    let (give, handoff) = mpsc::sync_channel(1);
    let (ready, receive) = mpsc::channel();
    owner()?
        .try_send(Ticket {
            deadline,
            ready,
            handoff,
        })
        .map_err(|e| match e {
            mpsc::TrySendError::Full(_) => "queue_full",
            mpsc::TrySendError::Disconnected(_) => "engine_unavailable",
        })?;
    queue.measure(started, || wait(receive, deadline, stopped))?;
    if stopped() {
        return Err("cancelled");
    }
    let (response, take) = mpsc::channel();
    let cancel = Arc::new(AtomicBool::new(false));
    give.send(Job {
        settings: settings.clone(),
        cancel: Arc::clone(&cancel),
        response,
        started,
        question: question.into(),
        context: context.into(),
        items: items.iter().map(|v| String::from(*v)).collect(),
    })
    .map_err(|_| "engine_unavailable")?;
    let outcome = wait(take, deadline, stopped);
    cancel.store(true, Ordering::Release);
    outcome?
}
