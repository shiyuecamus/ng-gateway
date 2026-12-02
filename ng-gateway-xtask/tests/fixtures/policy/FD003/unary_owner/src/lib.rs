use std::{
    ops::Deref,
    sync::atomic::{AtomicUsize, Ordering},
};

pub struct Flag {
    pub enabled: bool,
}

pub enum Mode {
    Disabled,
    Enabled,
}

static OBSERVATIONS: AtomicUsize = AtomicUsize::new(0);

impl Flag {
    pub fn ready(&self) -> bool {
        self.enabled
    }
}

pub struct Proxy(pub foreign::Flag);

impl Deref for Proxy {
    type Target = foreign::Flag;

    fn deref(&self) -> &Self::Target {
        OBSERVATIONS.fetch_add(1, Ordering::Relaxed);
        &self.0
    }
}

pub fn local_field(value: &Flag) -> bool {
    value.enabled
}

pub fn classify_mode(value: &Mode) -> bool {
    match *value {
        Mode::Disabled => false,
        Mode::Enabled => true,
    }
}

pub fn observe_field(value: &Flag) -> bool {
    OBSERVATIONS.fetch_add(1, Ordering::Relaxed);
    value.enabled
}

pub fn indirect_field(value: &Proxy) -> bool {
    value.enabled
}

pub fn globally_enabled(_value: &Flag) -> bool {
    true
}

pub fn foreign_field(value: &foreign::Flag) -> bool {
    value.enabled
}

#[cfg(test)]
mod tests {
    use super::{
        classify_mode, foreign_field, globally_enabled, indirect_field, local_field, observe_field,
        Flag, Mode, Proxy, OBSERVATIONS,
    };
    use std::sync::atomic::Ordering;

    #[test]
    fn owner_and_effects_are_observable() {
        let owned = Flag { enabled: false };
        assert_eq!(local_field(&owned), owned.ready());
        assert!(globally_enabled(&owned));
        assert!(!classify_mode(&Mode::Disabled));
        assert!(classify_mode(&Mode::Enabled));
        assert_eq!(OBSERVATIONS.load(Ordering::Relaxed), 0);
        assert!(!observe_field(&owned));
        assert_eq!(OBSERVATIONS.load(Ordering::Relaxed), 1);
        assert!(indirect_field(&Proxy(foreign::Flag { enabled: true })));
        assert_eq!(OBSERVATIONS.load(Ordering::Relaxed), 2);
        assert!(foreign_field(&foreign::Flag { enabled: true }));
        assert_eq!(OBSERVATIONS.load(Ordering::Relaxed), 2);
    }
}
