//! One admitted token table owns receive eligibility and original outbound material.

use super::{keys::ChannelKeys, Role};
use chrono::Duration;
use hashbrown::HashMap;
use ng_gateway_runtime::admission::{ByteBudget, ByteLease};
use opcua_crypto::SecurityPolicy;
use opcua_types::{ChannelSecurityToken, DateTime, StatusCode};
use std::{
    alloc::Layout,
    sync::atomic::{AtomicU32, Ordering},
    time::Instant,
};

/// All deadlines derive once from the negotiated lifetime and monotonic clock.
#[derive(Clone, Copy, Debug)]
pub(super) struct TokenTiming {
    /// The negotiated 75 percent renewal point.
    pub(super) renew_at: Instant,
    /// The original sender deadline without receive grace.
    pub(super) send_until: Instant,
    /// The bounded additional Client receive grace.
    pub(super) accept_until: Instant,
}

impl TokenTiming {
    /// Convert one bounded negotiated wall-clock lifetime to fixed monotonic deadlines.
    pub(super) fn new(
        token: &ChannelSecurityToken,
        wall_now: DateTime,
        monotonic_now: Instant,
    ) -> Result<Self, StatusCode> {
        let lifetime = i64::from(token.revised_lifetime);
        let age = (wall_now - token.created_at).max(Duration::zero());
        if lifetime == 0 || age >= Duration::milliseconds(lifetime) {
            return Err(StatusCode::BadSecureChannelTokenUnknown);
        }
        let deadline = |milliseconds| {
            let remaining = (Duration::milliseconds(milliseconds) - age)
                .max(Duration::zero())
                .to_std()
                .map_err(|_| StatusCode::BadSecureChannelTokenUnknown)?;
            monotonic_now
                .checked_add(remaining)
                .ok_or(StatusCode::BadSecureChannelTokenUnknown)
        };
        Ok(Self {
            renew_at: deadline(lifetime * 3 / 4)?,
            send_until: deadline(lifetime)?,
            accept_until: deadline((lifetime * 5 + 3) / 4)?,
        })
    }

    /// A Server never applies the Client-only late-message grace.
    fn receive_deadline(self, role: &Role) -> Instant {
        if *role == Role::Server {
            self.send_until
        } else {
            self.accept_until
        }
    }
}

/// None has timing and identity even though it has no key allocations.
pub(super) struct ChannelToken {
    /// The original pinned verification/decryption material, absent for None.
    pub(super) remote: Option<ChannelKeys>,
    /// Original pinned outbound material shared by prepared headers.
    pub(super) local: Option<ChannelKeys>,
    /// Immutable role-specific lifetime decision for this issuance.
    pub(super) timing: TokenTiming,
    /// Checked issuance order independent of numeric token identifiers.
    pub(super) generation: u64,
}

/// Map entries and their stable key observers retire before the backing lease.
pub(super) struct ChannelTokens {
    /// Actual token/key owners whose storage is admitted before growth.
    pub(super) entries: HashMap<u32, ChannelToken>,
    /// Most recently installed valid issuance.
    latest_id: u32,
    /// One monotonic Server selector, advanced by expiry or validated peer observation.
    outbound_id: AtomicU32,
    /// Older received generations cannot become eligible again.
    received_generation: u64,
    /// Monotonic local issuance counter, never a wire identifier.
    generation: u64,
    /// Last field: entries and their keys retire before table credit.
    backing: ByteLease,
}

impl ChannelTokens {
    /// Capture the original aggregate without allocating table backing.
    pub(super) fn new(budget: &ByteBudget) -> Self {
        Self {
            entries: HashMap::new(),
            latest_id: 0,
            outbound_id: AtomicU32::new(0),
            received_generation: 0,
            generation: 0,
            backing: ByteLease::new(budget.clone()),
        }
    }

    /// Retire actual entries before returning their table allocation credit.
    pub(super) fn clear(&mut self) {
        drop(std::mem::take(&mut self.entries));
        let _ = self.backing.shrink_to(0);
        self.latest_id = 0;
        *self.outbound_id.get_mut() = 0;
        self.received_generation = 0;
        self.generation = 0;
    }

    /// Observe the latest issued wire identity without choosing a sending token.
    pub(super) fn latest_id(&self) -> u32 {
        self.latest_id
    }

    /// Refuse reattachment to another aggregate domain.
    pub(super) fn is_admitted_by(&self, budget: &ByteBudget) -> bool {
        self.backing.is_admitted_by(budget)
    }

    /// Borrow the latest immutable timing/material owner.
    pub(super) fn latest(&self) -> Option<&ChannelToken> {
        self.entries.get(&self.latest_id)
    }

    /// Prepare every fallible key/backing operation before publishing a generation.
    pub(super) fn install(
        &mut self,
        token: &ChannelSecurityToken,
        remote_nonce: &[u8],
        local_nonce: &[u8],
        policy: SecurityPolicy,
        role: &Role,
    ) -> Result<(), StatusCode> {
        if self.entries.contains_key(&token.token_id) {
            return Err(StatusCode::BadSecureChannelTokenUnknown);
        }
        let generation = self
            .generation
            .checked_add(1)
            .ok_or(StatusCode::BadOutOfRange)?;
        let now = Instant::now();
        let timing = TokenTiming::new(token, DateTime::now(), now)?;
        let (remote, local) = if policy == SecurityPolicy::None {
            (None, None)
        } else {
            if local_nonce.len() != policy.secure_channel_nonce_length() {
                return Err(StatusCode::BadNonceInvalid);
            }
            let remote = policy
                .make_secure_channel_keys(local_nonce, remote_nonce)
                .map_err(|e| e.status())?;
            let local = policy
                .make_secure_channel_keys(remote_nonce, local_nonce)
                .map_err(|e| e.status())?;
            let budget = self.backing.budget();
            (
                Some(ChannelKeys::new(remote, budget)?),
                Some(ChannelKeys::new(local, budget)?),
            )
        };
        // Only expired entries may retire during a refused installation; valid state is preserved.
        self.entries
            .retain(|_, value| now < value.timing.receive_deadline(role));
        self.reserve(1)?;
        self.entries.insert(
            token.token_id,
            ChannelToken {
                remote,
                local,
                timing,
                generation,
            },
        );
        if *role != Role::Server || !self.entries.contains_key(self.outbound_id.get_mut()) {
            *self.outbound_id.get_mut() = token.token_id;
        }
        self.latest_id = token.token_id;
        self.generation = generation;
        Ok(())
    }

    /// Sending may switch on expiry; a Server otherwise waits for a validated peer observation.
    pub(super) fn outbound(
        &self,
        role: &Role,
        now: Instant,
    ) -> Result<(u32, &ChannelToken), StatusCode> {
        let latest = || {
            self.latest()
                .filter(|t| now < t.timing.send_until)
                .map(|t| (self.latest_id, t))
                .ok_or(StatusCode::BadSecureChannelTokenUnknown)
        };
        if *role != Role::Server {
            return latest();
        }
        let selected = self.outbound_id.load(Ordering::Relaxed);
        if let Some(token) = self
            .entries
            .get(&selected)
            .filter(|t| now < t.timing.send_until)
        {
            return Ok((selected, token));
        }
        let candidate = latest()?;
        // The enclosing immutable channel borrow/read guard already protects all material.
        // Only this inline selector changes among concurrent header preparations; no new
        // map/key publication relies on atomic ordering. Another preparation can only
        // choose the same fixed latest generation, so one strong CAS is sufficient.
        match self.outbound_id.compare_exchange(
            selected,
            candidate.0,
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            Ok(_) => Ok(candidate),
            Err(current) => self
                .entries
                .get(&current)
                .filter(|t| now < t.timing.send_until)
                .map(|t| (current, t))
                .ok_or(StatusCode::BadSecureChannelTokenUnknown),
        }
    }

    /// Validation is read-only until signature, channel and sequence checks have all succeeded.
    pub(super) fn receive(
        &self,
        token_id: u32,
        role: &Role,
        now: Instant,
    ) -> Result<&ChannelToken, StatusCode> {
        self.entries
            .get(&token_id)
            .filter(|t| {
                t.generation >= self.received_generation && now < t.timing.receive_deadline(role)
            })
            .ok_or(StatusCode::BadSecureChannelTokenUnknown)
    }

    /// The caller holds the channel exclusively after all fallible receive checks.
    pub(super) fn observe(&mut self, token_id: u32, role: &Role) {
        if let Some(token) = self.entries.get(&token_id) {
            if token.generation > self.received_generation {
                self.received_generation = token.generation;
                let selected = *self.outbound_id.get_mut();
                if *role == Role::Server
                    && self
                        .entries
                        .get(&selected)
                        .is_none_or(|current| current.generation < token.generation)
                {
                    *self.outbound_id.get_mut() = token_id;
                }
            }
        }
    }

    /// Actual I/O obeys role selection without changing an existing prepared key or sequence.
    pub(super) fn validate_send(&self, generation: u64, role: &Role) -> Result<(), StatusCode> {
        let (_, selected) = self.outbound(role, Instant::now())?;
        if generation > selected.generation
            || (*role != Role::Server && generation != selected.generation)
        {
            Err(StatusCode::BadSecureChannelTokenUnknown)
        } else {
            Ok(())
        }
    }

    /// Admit logical token-record slots before insertion in the original channel domain.
    /// Pinned key payloads keep their independent owners; private native bucket/control
    /// allocations and internal rehash peaks are outside this data-slot measure.
    pub(super) fn reserve(&mut self, additional: usize) -> Result<(), StatusCode> {
        let required = self
            .entries
            .len()
            .checked_add(additional)
            .ok_or(StatusCode::BadEncodingLimitsExceeded)?;
        let old = self.backing.bytes();
        let bytes = Layout::array::<(u32, ChannelToken)>(required)
            .map_err(|_| StatusCode::BadEncodingLimitsExceeded)?
            .size()
            .max(old);
        if !self.backing.grow(bytes - old) {
            return Err(StatusCode::BadEncodingLimitsExceeded);
        }
        if self.entries.try_reserve(additional).is_err() {
            if !self.backing.shrink_to(old) {
                return Err(StatusCode::BadInternalError);
            }
            return Err(StatusCode::BadOutOfMemory);
        }
        Ok(())
    }
}
