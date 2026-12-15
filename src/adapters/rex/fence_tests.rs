use super::fence::{complete, FencedInput, PasteError};
use crate::adapters::{InputEffect, InputResult};
use crate::core::message::SendError;

struct ExpiringCheck {
    checks: usize,
    at: usize,
    enters: usize,
}
impl FencedInput for ExpiringCheck {
    async fn paste(&mut self, _: String, effect: &InputEffect) -> Result<(), PasteError> {
        effect.mark_written();
        Ok(())
    }
    async fn enter(&mut self) -> Result<(), SendError> {
        self.enters += 1;
        Ok(())
    }
    async fn recheck(&mut self) -> Result<(), SendError> {
        self.checks += 1;
        if self.checks == self.at {
            tokio::time::advance(crate::core::TARGET_SLOT_LIMIT).await;
        }
        Ok(())
    }
}

#[tokio::test(start_paused = true)]
async fn rrc2_01_proof_mint_boundary_rejects_expired_final_check() {
    let mut wire = ExpiringCheck {
        checks: 0,
        at: 2,
        enters: 0,
    };
    let deadline = tokio::time::Instant::now() + crate::core::TARGET_SLOT_LIMIT;
    let result = complete(
        deadline,
        &mut wire,
        "owned proof boundary".into(),
        &InputEffect::default(),
    )
    .await;
    assert_eq!(wire.enters, 1);
    assert!(
        matches!(result, InputResult::Unknown),
        "expired check minted proof"
    );
}

#[tokio::test(start_paused = true)]
async fn rrc2_01_expiry_after_pre_enter_check_withholds_enter() {
    let mut wire = ExpiringCheck {
        checks: 0,
        at: 1,
        enters: 0,
    };
    let deadline = tokio::time::Instant::now() + crate::core::TARGET_SLOT_LIMIT;
    let result = complete(
        deadline,
        &mut wire,
        "owned pre-enter boundary".into(),
        &InputEffect::default(),
    )
    .await;
    assert!(matches!(result, InputResult::UnsubmittedText));
    assert_eq!(wire.enters, 0);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Fault {
    None,
    RestartBeforePaste,
    RestartAfterPaste,
    ExitRootBeforeEnter,
    ExitOwnerBeforeEnter,
    DeadBlockAcknowledgesEnter,
}

struct Wire {
    fault: Fault,
    checks: usize,
    pastes: usize,
    enters: usize,
}

impl FencedInput for Wire {
    async fn paste(&mut self, _: String, effect: &InputEffect) -> Result<(), PasteError> {
        if self.fault == Fault::RestartBeforePaste {
            return Err(super::wire::unavailable("socket closed before paste bytes").into());
        }
        self.pastes += 1;
        effect.mark_written();
        Ok(())
    }

    async fn enter(&mut self) -> Result<(), SendError> {
        self.enters += 1;
        Ok(())
    }

    async fn recheck(&mut self) -> Result<(), SendError> {
        self.checks += 1;
        let missing = matches!(
            (self.fault, self.checks),
            (
                Fault::RestartAfterPaste | Fault::ExitRootBeforeEnter | Fault::ExitOwnerBeforeEnter,
                1
            ) | (Fault::DeadBlockAcknowledgesEnter, 2)
        );
        if missing {
            return Err(super::wire::unavailable(
                "verified generation or owner absent",
            ));
        }
        Ok(())
    }
}

#[tokio::test]
async fn m2_rex_fence_start_is_no_effect_until_bytes_and_no_reconnect_after_write() {
    for (fault, started, pastes, enters) in [
        (Fault::RestartBeforePaste, false, 0, 0),
        (Fault::RestartAfterPaste, true, 1, 0),
        (Fault::ExitRootBeforeEnter, true, 1, 0),
        (Fault::ExitOwnerBeforeEnter, true, 1, 0),
        (Fault::DeadBlockAcknowledgesEnter, true, 1, 1),
        (Fault::None, true, 1, 1),
    ] {
        let effect = InputEffect::default();
        let mut wire = Wire {
            fault,
            checks: 0,
            pastes: 0,
            enters: 0,
        };
        let result = complete(
            tokio::time::Instant::now() + crate::core::TARGET_SLOT_LIMIT,
            &mut wire,
            "bounded input".into(),
            &effect,
        )
        .await;
        assert_eq!(effect.has_written(), started);
        assert_eq!((wire.pastes, wire.enters), (pastes, enters));
        match (fault, result) {
            (Fault::RestartBeforePaste, InputResult::Refused(error)) => {
                assert_eq!(error.code, "backend_unavailable");
            }
            (
                Fault::RestartAfterPaste | Fault::ExitRootBeforeEnter | Fault::ExitOwnerBeforeEnter,
                InputResult::UnsubmittedText,
            ) => {}
            (Fault::DeadBlockAcknowledgesEnter, InputResult::Unknown) => {}
            (Fault::None, InputResult::Accepted(proof)) => {
                assert_eq!(proof.operation(), "rex.block.event+send-key");
            }
            _ => panic!("wrong submission phase"),
        }
    }
}
