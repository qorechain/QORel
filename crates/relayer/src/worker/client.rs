use core::convert::Infallible;
use core::time::Duration;
use crossbeam_channel::Receiver;
use retry::delay::Fibonacci;
use retry::retry_with_index;
use tracing::{debug, debug_span, error_span, trace, warn};

use ibc_relayer_types::core::ics02_client::events::UpdateClient;
use ibc_relayer_types::events::IbcEvent;

use crate::util::retry::clamp_total;
use crate::util::task::{spawn_background_task, Next, TaskError, TaskHandle};
use crate::{
    chain::handle::ChainHandle,
    foreign_client::{ForeignClient, MisbehaviourResults},
};

use super::WorkerCmd;

const REFRESH_CHECK_INTERVAL: Duration = Duration::from_secs(5); // 5 seconds
const INITIAL_BACKOFF: Duration = Duration::from_secs(5); // 5 seconds
const MAX_REFRESH_DELAY: Duration = Duration::from_secs(60 * 60); // 1 hour
const MAX_REFRESH_TOTAL_DELAY: Duration = Duration::from_secs(60 * 60 * 24); // 1 day

pub fn spawn_refresh_client<ChainA: ChainHandle, ChainB: ChainHandle>(
    mut client: ForeignClient<ChainA, ChainB>,
) -> Option<TaskHandle> {
    if client.is_expired_or_frozen() {
        warn!(
            client = %client.id,
            "skipping refresh client task on frozen client",
        );

        return None;
    }

    Some(spawn_background_task(
        error_span!(
            "worker.client.refresh",
            client = %client.id,
            src_chain = %client.src_chain.id(),
            dst_chain = %client.dst_chain.id(),
        ),
        Some(REFRESH_CHECK_INTERVAL),
        move || {
            // Try to refresh the client, but only if the refresh window has expired.
            // If the refresh fails, retry according to the given strategy.
            let res = retry_with_index(refresh_strategy(), |_| client.refresh());

            match res {
                // If `client.refresh()` was successful, continue
                Ok(_) => Ok(Next::Continue),

                // If `client.refresh()` failed and the retry mechanism
                // exceeded the maximum delay, return a fatal error.
                Err(e) => Err(TaskError::Fatal(Box::new(e))),
            }
        },
    ))
}

pub fn detect_misbehavior_task<ChainA: ChainHandle, ChainB: ChainHandle>(
    receiver: Receiver<WorkerCmd>,
    client: ForeignClient<ChainB, ChainA>,
) -> Option<TaskHandle> {
    if client.is_expired_or_frozen() {
        warn!(
            client = %client.id(),
            src_chain = %client.src_chain.id(),
            dst_chain = %client.dst_chain.id(),
            "skipping detect misbehavior task on frozen client",
        );

        return None;
    }

    let mut initial_check_done = false;
    let mut checks_disabled = false;

    let handle = spawn_background_task(
        error_span!(
            "worker.client.misbehaviour",
            client = %client.id,
            src_chain = %client.src_chain.id(),
            dst_chain = %client.dst_chain.id(),
        ),
        Some(Duration::from_millis(600)),
        move || -> Result<Next, TaskError<Infallible>> {
            if !initial_check_done {
                initial_check_done = true;

                debug!("doing initial misbehavior check");
                let result = client.detect_misbehaviour_and_submit_evidence(None);
                debug!("misbehavior detection result: {:?}", result);
            }

            // Keep draining the channel even when the checks are disabled.
            if let Ok(WorkerCmd::IbcEvents { batch }) = receiver.try_recv() {
                trace!("received batch: {:?}", batch);

                if checks_disabled {
                    return Ok(Next::Continue);
                }

                for event_with_height in batch.events {
                    if let IbcEvent::UpdateClient(update) = event_with_height.event {
                        match on_client_update(&client, update) {
                            CheckOutcome::Continue => continue,
                            CheckOutcome::Disable => {
                                checks_disabled = true;
                                break;
                            }
                            CheckOutcome::Exit => return Ok(Next::Abort),
                        }
                    }
                }
            }

            Ok(Next::Continue)
        },
    );

    Some(handle)
}

/// What the misbehaviour task does after checking one client update.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CheckOutcome {
    /// Keep checking further updates.
    Continue,
    /// Stop checking, but keep the task alive.
    ///
    /// A client worker is removed as a whole, refresh task included, as soon as
    /// one of its tasks stops. Ending this task would therefore silently stop
    /// the client from being refreshed, until it expires.
    Disable,
    /// End the task, and the client worker with it.
    Exit,
}

impl From<&MisbehaviourResults> for CheckOutcome {
    fn from(result: &MisbehaviourResults) -> Self {
        match result {
            MisbehaviourResults::ValidClient => Self::Continue,
            // can retry in next call
            MisbehaviourResults::VerificationError => Self::Continue,
            // skip misbehaviour checking if chain does not have support for it (i.e. client
            // update event does not include the header)
            MisbehaviourResults::CannotExecute => Self::Disable,
            // the client is now frozen, there is nothing left to refresh
            MisbehaviourResults::EvidenceSubmitted(_) => Self::Exit,
        }
    }
}

fn on_client_update<ChainA: ChainHandle, ChainB: ChainHandle>(
    client: &ForeignClient<ChainB, ChainA>,
    update: UpdateClient,
) -> CheckOutcome {
    let _span = debug_span!(
        "on_client_update",
        client = %update.client_id(),
        client_type = %update.client_type(),
        height = %update.consensus_height(),
    );

    debug!("checking misbehavior for updated client");

    let result = client.detect_misbehaviour_and_submit_evidence(Some(update));

    trace!("misbehavior detection result: {:?}", result);

    let outcome = CheckOutcome::from(&result);

    debug!(?outcome, "misbehavior check done");

    if outcome == CheckOutcome::Disable {
        warn!("misbehaviour checks are disabled for this client, it is still refreshed");
    }

    outcome
}

fn refresh_strategy() -> impl Iterator<Item = Duration> {
    clamp_total(
        Fibonacci::from(INITIAL_BACKOFF),
        MAX_REFRESH_DELAY,
        MAX_REFRESH_TOTAL_DELAY,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_check_does_not_end_the_client_worker() {
        for result in [
            MisbehaviourResults::ValidClient,
            MisbehaviourResults::VerificationError,
            MisbehaviourResults::CannotExecute,
        ] {
            assert_ne!(
                CheckOutcome::from(&result),
                CheckOutcome::Exit,
                "{result:?}"
            );
        }
    }

    #[test]
    fn checks_resume_after_a_verification_error() {
        assert_eq!(
            CheckOutcome::from(&MisbehaviourResults::VerificationError),
            CheckOutcome::Continue
        );
    }

    #[test]
    fn submitted_evidence_ends_the_client_worker() {
        assert_eq!(
            CheckOutcome::from(&MisbehaviourResults::EvidenceSubmitted(vec![])),
            CheckOutcome::Exit
        );
    }
}
