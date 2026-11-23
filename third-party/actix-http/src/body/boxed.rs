use std::{
    error::Error as StdError,
    fmt, io,
    mem::size_of_val,
    pin::Pin,
    task::{Context, Poll},
};

use bytes::Bytes;
use fallible_collections::FallibleBox;
use ng_gateway_runtime::admission::{ByteBudget, ByteLease};

use super::{BodySize, MessageBody, MessageBodyMapErr};
use crate::body;

/// A boxed message body with boxed errors.
#[derive(Debug)]
pub struct BoxBody(BoxBodyInner);

enum BoxBodyInner {
    None(body::None),
    Bytes(Bytes),
    Stream {
        body: Pin<Box<dyn MessageBody<Error = Box<dyn StdError>>>>,
        // The Box is physically freed before its original allocation receipt.
        _lease: Option<ByteLease>,
    },
}

impl fmt::Debug for BoxBodyInner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::None(arg0) => f.debug_tuple("None").field(arg0).finish(),
            Self::Bytes(arg0) => f.debug_tuple("Bytes").field(arg0).finish(),
            Self::Stream { .. } => f.debug_tuple("Stream").field(&"dyn MessageBody").finish(),
        }
    }
}

impl BoxBody {
    /// Boxes body type, erasing type information.
    ///
    /// If the body type to wrap is unknown or generic it is better to use [`MessageBody::boxed`] to
    /// avoid double boxing.
    #[inline]
    pub fn new<B>(body: B) -> Self
    where
        B: MessageBody + 'static,
    {
        match body.size() {
            BodySize::None => Self(BoxBodyInner::None(body::None)),
            _ => match body.try_into_bytes() {
                Ok(bytes) => Self(BoxBodyInner::Bytes(bytes)),
                Err(body) => {
                    let body = MessageBodyMapErr::new(body, Into::into);
                    Self(BoxBodyInner::Stream {
                        body: Box::pin(body),
                        _lease: None,
                    })
                }
            },
        }
    }

    /// Fallibly erase a body after charging its concrete stream allocation to the original domain.
    ///
    /// Already complete bytes and absent bodies need no erasure allocation. The stream's receipt
    /// remains outside its Box so physical destruction precedes quota return. `WouldBlock` reports
    /// admission refusal; `OutOfMemory` reports a physical allocation failure. Neither is retried.
    pub fn try_new<B>(body: B, budget: &ByteBudget) -> io::Result<Self>
    where
        B: MessageBody + 'static,
    {
        match body.size() {
            BodySize::None => Ok(Self(BoxBodyInner::None(body::None))),
            _ => match body.try_into_bytes() {
                Ok(bytes) => Ok(Self(BoxBodyInner::Bytes(bytes))),
                Err(body) => {
                    let body = MessageBodyMapErr::new(body, Into::into);
                    let lease = budget
                        .reserve(size_of_val(&body))
                        .ok_or(io::ErrorKind::WouldBlock)?;
                    let body = <Box<_> as FallibleBox<_>>::try_new(body)
                        .map_err(|_| io::ErrorKind::OutOfMemory)?;
                    Ok(Self(BoxBodyInner::Stream {
                        body: Box::into_pin(body),
                        _lease: Some(lease),
                    }))
                }
            },
        }
    }

    /// Returns a mutable pinned reference to the inner message body type.
    #[inline]
    pub fn as_pin_mut(&mut self) -> Pin<&mut Self> {
        Pin::new(self)
    }
}

impl MessageBody for BoxBody {
    type Error = Box<dyn StdError>;

    #[inline]
    fn size(&self) -> BodySize {
        match &self.0 {
            BoxBodyInner::None(none) => none.size(),
            BoxBodyInner::Bytes(bytes) => bytes.size(),
            BoxBodyInner::Stream { body, .. } => body.size(),
        }
    }

    #[inline]
    fn poll_next(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Bytes, Self::Error>>> {
        match &mut self.0 {
            BoxBodyInner::None(body) => Pin::new(body).poll_next(cx).map_err(|err| match err {}),
            BoxBodyInner::Bytes(body) => Pin::new(body).poll_next(cx).map_err(|err| match err {}),
            BoxBodyInner::Stream { body, .. } => Pin::new(body).poll_next(cx),
        }
    }

    #[inline]
    fn try_into_bytes(self) -> Result<Bytes, Self> {
        match self.0 {
            BoxBodyInner::None(body) => Ok(body.try_into_bytes().unwrap()),
            BoxBodyInner::Bytes(body) => Ok(body.try_into_bytes().unwrap()),
            _ => Err(self),
        }
    }

    #[inline]
    fn boxed(self) -> BoxBody {
        self
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::Cell, rc::Rc, task::Waker};

    use static_assertions::{assert_impl_all, assert_not_impl_any};

    use super::*;
    use crate::body::to_bytes;

    assert_impl_all!(BoxBody: fmt::Debug, MessageBody, Unpin);
    assert_not_impl_any!(BoxBody: Send, Sync);

    /// Observe the actual erased body's retirement while its original allocation remains charged.
    struct RetainedBody {
        /// Original allocation authority observed during retirement.
        budget: ByteBudget,
        /// Actual body destructors, including refused construction.
        drops: Rc<Cell<usize>>,
        /// Original charge still present during the body destructor.
        credit_at_drop: Rc<Cell<usize>>,
        /// Whether the allocation-free fixture chunk has been returned.
        emitted: bool,
    }

    impl MessageBody for RetainedBody {
        type Error = io::Error;

        /// Require stream erasure instead of the complete-bytes optimization.
        fn size(&self) -> BodySize {
            BodySize::Stream
        }

        /// Yield a static chunk without an unrelated fixture allocation.
        fn poll_next(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
        ) -> Poll<Option<Result<Bytes, Self::Error>>> {
            let this = self.get_mut();
            if this.emitted {
                Poll::Ready(None)
            } else {
                this.emitted = true;
                Poll::Ready(Some(Ok(Bytes::from_static(b"stream"))))
            }
        }
    }

    impl Drop for RetainedBody {
        /// Observe quota before the enclosing Box is physically destroyed.
        fn drop(&mut self) {
            self.drops.set(self.drops.get() + 1);
            self.credit_at_drop.set(self.budget.used_bytes());
        }
    }

    /// Quota refusal recovers and the admitted stream retains credit through body retirement.
    #[test]
    fn admitted_erasure_refuses_quota_then_retains_credit_through_body_retirement() -> io::Result<()>
    {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(4096).expect("test quota total"))
                .expect("test budget admission")
        };
        let drops = Rc::new(Cell::new(0));
        let credit_at_drop = Rc::new(Cell::new(0));
        let occupied = budget
            .reserve(budget.limit() - budget.used_bytes())
            .ok_or(io::ErrorKind::Other)?;
        let make = || RetainedBody {
            budget: budget.clone(),
            drops: Rc::clone(&drops),
            credit_at_drop: Rc::clone(&credit_at_drop),
            emitted: false,
        };
        let refused = BoxBody::try_new(make(), &budget);
        assert!(matches!(refused, Err(error) if error.kind() == io::ErrorKind::WouldBlock));
        assert_eq!(drops.get(), 1);
        assert_eq!(budget.used_bytes(), budget.limit());
        drop(occupied);
        let mut body = BoxBody::try_new(make(), &budget)?;
        let held = budget.used_bytes();
        assert!(held > ByteBudget::control_bytes().expect("root layout"));
        let mut context = Context::from_waker(Waker::noop());
        assert!(
            matches!(Pin::new(&mut body).poll_next(&mut context), Poll::Ready(Some(Ok(bytes))) if bytes == b"stream"[..])
        );
        assert!(Pin::new(&mut body).poll_next(&mut context).is_ready());
        assert_eq!(budget.used_bytes(), held);
        drop(body);
        assert_eq!(drops.get(), 2);
        assert_eq!(credit_at_drop.get(), held);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    /// Complete representations preserve the original allocation-free erasure behavior.
    #[test]
    fn complete_bytes_and_absent_body_need_no_erasure_quota() -> io::Result<()> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(0).expect("test quota total"))
                .expect("test budget admission")
        };
        let absent = BoxBody::try_new(body::None, &budget)?;
        assert_eq!(absent.size(), BodySize::None);
        let bytes = BoxBody::try_new(Bytes::from_static(b"complete"), &budget)?
            .try_into_bytes()
            .map_err(|_| io::ErrorKind::Other)?;
        assert_eq!(bytes, b"complete"[..]);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    #[actix_rt::test]
    async fn nested_boxed_body() {
        let body = Bytes::from_static(&[1, 2, 3]);
        let boxed_body = BoxBody::new(BoxBody::new(body));

        assert_eq!(
            to_bytes(boxed_body).await.unwrap(),
            Bytes::from(vec![1, 2, 3]),
        );
    }
}
