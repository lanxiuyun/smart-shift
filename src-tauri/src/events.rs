use crate::platform::windows::WatcherEvent;

pub trait WatcherEventSink: Send + Sync {
    fn watcher_event(&self, event: WatcherEvent);
    fn vscode_events(&self, events: Vec<String>);
}
