use std::{error::Error, fmt, io};

#[derive(Debug)]
pub struct JournalFault(pub io::Error);

impl fmt::Display for JournalFault {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str("journal operation failed")
    }
}

impl Error for JournalFault {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(&self.0)
    }
}

type Erased = ();

impl From<JournalFault> for Erased {
    fn from(_: JournalFault) {}
}

#[derive(Debug)]
pub struct OperationFault(JournalFault);

impl fmt::Display for OperationFault {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str("operation failed")
    }
}

impl Error for OperationFault {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(&self.0)
    }
}

impl From<JournalFault> for OperationFault {
    fn from(fault: JournalFault) -> Self {
        Self(fault)
    }
}

#[derive(Debug)]
pub struct TextFault(String);

impl fmt::Display for TextFault {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(&self.0)
    }
}

impl Error for TextFault {}

impl From<JournalFault> for TextFault {
    fn from(fault: JournalFault) -> Self {
        Self(fault.to_string())
    }
}

impl From<Box<dyn Error>> for TextFault {
    fn from(fault: Box<dyn Error>) -> Self {
        Self(fault.to_string())
    }
}

#[derive(Debug)]
pub struct DiagnosticFault {
    cause: JournalFault,
    message: String,
}

impl fmt::Display for DiagnosticFault {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(&self.message)
    }
}

impl Error for DiagnosticFault {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(&self.cause)
    }
}

impl From<JournalFault> for DiagnosticFault {
    fn from(fault: JournalFault) -> Self {
        Self { message: fault.to_string(), cause: fault }
    }
}

pub struct Signal;

impl From<Signal> for () {
    fn from(_: Signal) {}
}

#[derive(Debug)]
pub struct Wrapped<E>(pub E);

impl<E: Error> fmt::Display for Wrapped<E> {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str("bounded operation failed")
    }
}

impl<E: Error + 'static> Error for Wrapped<E> {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(&self.0)
    }
}

impl<E: Error + 'static> From<Wrapped<E>> for () {
    fn from(_: Wrapped<E>) {}
}

#[cfg(test)]
fn discard(error: JournalFault) -> Result<(), Erased> {
    Err(error)?;
    Ok(())
}

pub fn preserve(error: JournalFault) -> Result<(), OperationFault> {
    Err(error)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{discard, preserve, DiagnosticFault, JournalFault, TextFault, Wrapped};
    use std::{error::Error, io};

    fn discard_wrapped(error: io::Error) -> Result<(), ()> {
        Err(Wrapped(error))?;
        Ok(())
    }

    #[test]
    fn actual_cause_retention() -> Result<(), Box<dyn Error>> {
        assert_eq!(discard(JournalFault(io::ErrorKind::WriteZero.into())), Err(()));
        let erased = discard_wrapped(io::ErrorKind::BrokenPipe.into());
        assert_eq!(erased, Err(()));
        let Err(failure) = preserve(JournalFault(io::ErrorKind::WriteZero.into())) else {
            panic!("The operation must fail");
        };
        let cause = failure
            .source()
            .and_then(Error::source)
            .and_then(|error| error.downcast_ref::<io::Error>())
            .ok_or("the original cause must be reachable")?;
        assert_eq!(cause.kind(), io::ErrorKind::WriteZero);
        let text = TextFault::from(JournalFault(io::ErrorKind::BrokenPipe.into()));
        assert_eq!(text.to_string(), "journal operation failed");
        assert!(text.source().is_none());
        let boxed: Box<dyn Error> = Box::new(JournalFault(io::ErrorKind::TimedOut.into()));
        let boxed_text = TextFault::from(boxed);
        assert_eq!(boxed_text.to_string(), text.to_string());
        assert!(boxed_text.source().is_none());
        let diagnostic = DiagnosticFault::from(JournalFault(io::ErrorKind::BrokenPipe.into()));
        assert_eq!(diagnostic.to_string(), text.to_string());
        let cause = diagnostic
            .source()
            .and_then(Error::source)
            .and_then(|error| error.downcast_ref::<io::Error>())
            .ok_or("the diagnostic retains the original cause")?;
        assert_eq!(cause.kind(), io::ErrorKind::BrokenPipe);
        Ok(())
    }
}
