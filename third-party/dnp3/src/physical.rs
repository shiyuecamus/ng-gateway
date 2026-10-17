//! Optional synchronous observation of bytes accepted by the native physical transport.

/// An observer must be allocation-free, nonblocking and bounded on every I/O callback.
/// Counts are successful user-space reads/writes, including a partial write before an error.
pub trait PhysicalObserver: std::fmt::Debug + Send + Sync {
    /// Record bytes returned by an actual transport read.
    fn received(&self, bytes: usize);
    /// Record bytes accepted by an actual transport write.
    fn transmitted(&self, bytes: usize);
}
