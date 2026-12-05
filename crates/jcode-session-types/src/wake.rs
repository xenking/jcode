use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum StoredDisplayRole {
    AutomaticWake(WakeKinds),
    JarvisUser,
    System,
    BackgroundTask,
    FileActivity,
}

impl StoredDisplayRole {
    pub fn wire_name(self) -> String {
        match self {
            Self::AutomaticWake(kinds) => return kinds.display_role(),
            Self::JarvisUser => "jarvis_user",
            Self::System => "system",
            Self::BackgroundTask => "background_task",
            Self::FileActivity => "file_activity",
        }
        .into()
    }
}

/// Why the harness started a model turn, independently of the provider role.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[repr(u8)]
pub enum WakeKind {
    AwaitPending = 0,
    TodoReminder = 1,
    BackgroundElapsed = 2,
    BackgroundStalled = 3,
    AwaitResolved = 4,
    BackgroundFinished = 5,
    Scheduled = 6,
    WorkerReported = 7,
    DecisionAnswered = 8,
    WorkerStalled = 9,
    TodoContinuation = 10,
}

impl WakeKind {
    const ALL: [Self; 11] = [
        Self::AwaitPending,
        Self::TodoReminder,
        Self::BackgroundElapsed,
        Self::BackgroundStalled,
        Self::AwaitResolved,
        Self::BackgroundFinished,
        Self::Scheduled,
        Self::WorkerReported,
        Self::DecisionAnswered,
        Self::WorkerStalled,
        Self::TodoContinuation,
    ];

    pub fn is_batched(self) -> bool {
        matches!(
            self,
            Self::AwaitPending
                | Self::TodoReminder
                | Self::BackgroundElapsed
                | Self::BackgroundStalled
                | Self::WorkerStalled
        )
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::AwaitPending => "await still pending",
            Self::TodoReminder => "todo reminder",
            Self::BackgroundElapsed => "elapsed review",
            Self::BackgroundStalled => "background task stalled",
            Self::AwaitResolved => "await resolved",
            Self::BackgroundFinished => "background task finished",
            Self::Scheduled => "scheduled wake",
            Self::WorkerReported => "worker reported",
            Self::DecisionAnswered => "decision answered",
            Self::WorkerStalled => "worker stalled",
            Self::TodoContinuation => "todo continuation",
        }
    }
}

/// One model turn can be started by a digest of independently typed reasons.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct WakeKinds(u16);

impl WakeKinds {
    pub fn insert(&mut self, kind: WakeKind) {
        self.0 |= 1 << kind as u8;
    }

    pub fn iter(self) -> impl Iterator<Item = WakeKind> {
        WakeKind::ALL
            .into_iter()
            .filter(move |kind| self.0 & (1 << *kind as u8) != 0)
    }

    pub fn label(self) -> String {
        self.iter()
            .map(WakeKind::label)
            .collect::<Vec<_>>()
            .join(" · ")
    }

    /// Discriminator in the existing live and history display-role fields.
    pub fn display_role(self) -> String {
        format!("wake:{}", self.0)
    }

    pub fn from_display_role(role: &str) -> Option<Self> {
        let Ok(bits) = role.strip_prefix("wake:")?.parse() else {
            return None;
        };
        let kinds = Self(bits);
        kinds.iter().next().map(|_| kinds)
    }
}

impl From<WakeKind> for WakeKinds {
    fn from(kind: WakeKind) -> Self {
        let mut kinds = Self::default();
        kinds.insert(kind);
        kinds
    }
}
