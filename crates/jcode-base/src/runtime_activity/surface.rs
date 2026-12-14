use serde::{Deserialize, Serialize};
use std::future::Future;

/// The client surface that initiated a unit of runtime work.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Surface {
    Tui,
    DesktopBridge,
    #[default]
    Headless,
}

tokio::task_local! {
    static REQUEST_SURFACE: Surface;
}

impl Surface {
    pub fn from_client_name(name: Option<&str>) -> Self {
        match name.and_then(|name| name.split('/').next()) {
            Some("jcode-tui") => Self::Tui,
            Some(name) if name == "jcode-desktop" || name.starts_with("jcode-desktop-") => {
                Self::DesktopBridge
            }
            _ => Self::Headless,
        }
    }

    pub fn current() -> Self {
        REQUEST_SURFACE
            .try_with(|surface| *surface)
            .unwrap_or_default()
    }

    pub fn scope<F: Future>(self, future: F) -> impl Future<Output = F::Output> {
        REQUEST_SURFACE.scope(self, future)
    }
}
