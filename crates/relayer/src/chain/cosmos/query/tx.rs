use ibc_relayer_types::core::ics02_client::header::{AnyHeader, Header};
use ibc_relayer_types::core::ics02_client::height::Height;
use ibc_relayer_types::core::ics02_client::msgs::update_client::TYPE_URL as UPDATE_CLIENT_TYPE_URL;
use ibc_relayer_types::core::ics04_channel::packet::{Packet, Sequence};
use ibc_relayer_types::core::ics24_host::identifier::ChainId;
use ibc_relayer_types::core::ics24_host::identifier::ClientId;
use ibc_relayer_types::events::IbcEvent;
use ibc_relayer_types::Height as ICSHeight;
use tendermint::abci::Event;
use tendermint::Hash as TxHash;
use tendermint_rpc::endpoint::tx::Response as TxResponse;
use tendermint_rpc::{Client, HttpClient, Order, Url};
use tracing::warn;

use crate::chain::cosmos::query::{header_query, packet_query, tx_hash_query};
use crate::chain::cosmos::types::events;
use crate::chain::requests::{
    QueryClientEventRequest, QueryHeight, QueryPacketEventDataRequest, QueryTxHash, QueryTxRequest,
};
use crate::error::Error;
use crate::event::{ibc_event_try_from_abci_event, IbcEventWithHeight};

/// This function queries transactions for events matching certain criteria.
/// 1. Client Update request - returns a vector with at most one update client event
/// 2. Transaction event request - returns all IBC events resulted from a Tx execution
pub async fn query_txs(
    chain_id: &ChainId,
    rpc_client: &HttpClient,
    rpc_address: &Url,
    request: QueryTxRequest,
) -> Result<Vec<IbcEventWithHeight>, Error> {
    crate::time!("query_txs",
    {
        "src_chain": chain_id,
    });
    crate::telemetry!(query, chain_id, "query_txs");

    match request {
        QueryTxRequest::Client(request) => {
            crate::time!(
                "query_txs: single client update event",
                {
                    "src_chain": chain_id,
                }
            );

            // query the first Tx that includes the event matching the client request
            // Note: it is possible to have multiple Tx-es for same client and consensus height.
            // In this case it must be true that the client updates were performed with the
            // same header as the first one, otherwise a subsequent transaction would have
            // failed on chain. Therefore only one Tx is of interest and current API returns
            // the first one.
            let mut response = rpc_client
                .tx_search(
                    header_query(&request),
                    false,
                    1,
                    1, // get only the first Tx matching the query
                    Order::Ascending,
                )
                .await
                .map_err(|e| Error::rpc(rpc_address.clone(), e))?;

            if response.txs.is_empty() {
                return Ok(vec![]);
            }

            // the response must include a single Tx as specified in the query.
            assert!(
                response.txs.len() <= 1,
                "packet_from_tx_search_response: unexpected number of txs"
            );

            let tx = response.txs.remove(0);
            let event = update_client_from_tx_search_response(chain_id, &request, tx)?;

            Ok(event.into_iter().collect())
        }

        QueryTxRequest::Transaction(tx) => {
            crate::time!(
                "query_txs: transaction hash",
                {
                    "src_chain": chain_id,
                }
            );
            let mut response = rpc_client
                .tx_search(
                    tx_hash_query(&tx),
                    false,
                    1,
                    1, // get only the first Tx matching the query
                    Order::Ascending,
                )
                .await
                .map_err(|e| Error::rpc(rpc_address.clone(), e))?;

            if response.txs.is_empty() {
                Ok(vec![])
            } else {
                let tx = response.txs.remove(0);
                Ok(all_ibc_events_from_tx_search_response(chain_id, tx))
            }
        }
    }
}

/// This function queries transactions for packet events matching certain criteria.
///
/// It returns at most one packet event for each sequence specified in the request.
///    Note - there is no way to format the packet query such that it asks for Tx-es with either
///    sequence (the query conditions can only be AND-ed).
///    There is a possibility to include "<=" and ">=" conditions but it doesn't work with
///    string attributes (sequence is emitted as a string).
///    Therefore, for packets we perform one tx_search for each sequence.
///    Alternatively, a single query for all packets could be performed but it would return all
///    packets ever sent.
pub async fn query_packets_from_txs(
    chain_id: &ChainId,
    rpc_client: &HttpClient,
    rpc_address: &Url,
    request: &QueryPacketEventDataRequest,
) -> Result<Vec<IbcEventWithHeight>, Error> {
    crate::time!(
        "query_packets_from_txs",
        {
            "src_chain": chain_id,
        }
    );
    crate::telemetry!(query, chain_id, "query_packets_from_txs");

    let mut result: Vec<IbcEventWithHeight> = vec![];

    for seq in &request.sequences {
        // Query the latest 10 txs which include the event specified in the query request
        let response = rpc_client
            .tx_search(packet_query(request, *seq), false, 1, 10, Order::Descending)
            .await
            .map_err(|e| Error::rpc(rpc_address.clone(), e))?;

        if response.txs.is_empty() {
            continue;
        }

        let mut tx_events = vec![];

        // Process each tx in descending order
        for tx in response.txs {
            // Check if the tx contains and event which matches the query
            if let Some(event) = packet_from_tx_search_response(chain_id, request, *seq, &tx)? {
                // We found the event
                tx_events.push((event, tx.hash, tx.height));
            }
        }

        // If no event was found for this sequence, continue to the next sequence
        if tx_events.is_empty() {
            continue;
        }

        // If more than one event was found for this sequence, log a warning
        if tx_events.len() > 1 {
            warn!("more than one packet event found for sequence {seq}, this should not happen",);

            for (event, hash, height) in &tx_events {
                warn!("seq: {seq}, tx hash: {hash}, tx height: {height}, event: {event}",);
            }
        }

        // In either case, use the first (latest) event found for this sequence
        let (first_event, _, _) = tx_events.remove(0);
        result.push(first_event);
    }

    Ok(result)
}

/// This function queries packet events from a block at a specific height.
/// It returns packet events that match certain criteria (see [`filter_matching_event`]).
/// It returns at most one packet event for each sequence specified in the request.
pub async fn query_packets_from_block(
    chain_id: &ChainId,
    rpc_client: &HttpClient,
    rpc_address: &Url,
    request: &QueryPacketEventDataRequest,
) -> Result<Vec<IbcEventWithHeight>, Error> {
    crate::time!(
        "query_packets_from_block",
        {
            "src_chain": chain_id,
        }
    );
    crate::telemetry!(query, chain_id, "query_packets_from_block");

    let tm_height = match request.height.get() {
        QueryHeight::Latest => tendermint::block::Height::default(),
        QueryHeight::Specific(h) => {
            tendermint::block::Height::try_from(h.revision_height()).unwrap()
        }
    };

    let height = Height::new(chain_id.version(), u64::from(tm_height))
        .map_err(|_| Error::invalid_height_no_source())?;

    let block_results = rpc_client
        .block_results(tm_height)
        .await
        .map_err(|e| Error::rpc(rpc_address.clone(), e))?;

    let mut events: Vec<_> = block_results
        .begin_block_events
        .unwrap_or_default()
        .iter()
        .filter_map(|ev| filter_matching_event(ev, request, &request.sequences))
        .map(|ev| IbcEventWithHeight::new(ev, height))
        .collect();

    if let Some(txs) = block_results.txs_results {
        for tx in txs {
            events.extend(
                tx.events
                    .iter()
                    .filter_map(|ev| filter_matching_event(ev, request, &request.sequences))
                    .map(|ev| IbcEventWithHeight::new(ev, height)),
            )
        }
    }

    events.extend(
        block_results
            .end_block_events
            .unwrap_or_default()
            .iter()
            .filter_map(|ev| filter_matching_event(ev, request, &request.sequences))
            .map(|ev| IbcEventWithHeight::new(ev, height)),
    );

    // Since CometBFT 0.38, block events are returned in the
    // finalize_block_events field and the other *_block_events fields
    // are no longer present. We put these in place of the end_block_events
    // in older protocol.
    events.extend(
        block_results
            .finalize_block_events
            .iter()
            .filter_map(|ev| filter_matching_event(ev, request, &request.sequences))
            .map(|ev| IbcEventWithHeight::new(ev, height)),
    );

    Ok(events)
}

// Extracts from the Tx the update client event for the requested client and height.
// Note: in the Tx, there may have been multiple events, some of them may be
// for update of other clients that are not relevant to the request.
// For example, if we're querying for a transaction that includes the update for client X at
// consensus height H, it is possible that the transaction also includes an update client
// for client Y at consensus height H'. This is the reason the code iterates all event fields in the
// returned Tx to retrieve the relevant ones.
// Returns `None` if no matching event was found.
fn update_client_from_tx_search_response(
    chain_id: &ChainId,
    request: &QueryClientEventRequest,
    response: TxResponse,
) -> Result<Option<IbcEventWithHeight>, Error> {
    let height = ICSHeight::new(chain_id.version(), u64::from(response.height))
        .map_err(|_| Error::invalid_height_no_source())?;

    if let QueryHeight::Specific(specific_query_height) = request.query_height {
        if height > specific_query_height {
            return Ok(None);
        }
    };

    let tx_bytes = response.tx;
    Ok(response
        .tx_result
        .events
        .into_iter()
        .filter(|event| event.kind == request.event_id.as_str())
        .flat_map(|event| ibc_event_try_from_abci_event(&event).ok())
        .flat_map(|event| match event {
            IbcEvent::UpdateClient(update) => Some(update),
            _ => None,
        })
        .find(|update| {
            update.common.client_id == request.client_id
                && update.common.consensus_height == request.consensus_height
        })
        .map(|mut update| {
            if update.header.is_none() {
                update.header = header_from_update_client_tx(
                    &tx_bytes,
                    &request.client_id,
                    request.consensus_height,
                );
            }
            IbcEventWithHeight::new(IbcEvent::UpdateClient(update), height)
        }))
}

/// Type URLs of the messages that execute other messages in the same
/// transaction, and so may carry a `MsgUpdateClient` inside them.
const AUTHZ_EXEC_TYPE_URL: &str = "/cosmos.authz.v1beta1.MsgExec";
const GROUP_SUBMIT_PROPOSAL_TYPE_URL: &str = "/cosmos.group.v1.MsgSubmitProposal";
const ACCOUNTS_EXECUTE_TYPE_URL: &str = "/cosmos.accounts.v1.MsgExecute";
const ACCOUNTS_EXECUTE_BUNDLE_TYPE_URL: &str = "/cosmos.accounts.v1.MsgExecuteBundle";

/// How many wrapping messages are opened, at most, to reach a `MsgUpdateClient`.
pub const MAX_WRAPPED_MESSAGE_DEPTH: usize = 4;

/// `cosmos.group.v1.Exec.EXEC_TRY`: the proposal is executed in the same
/// transaction that submits it.
const GROUP_EXEC_TRY: i32 = 1;

mod wrapped {
    //! The fields QORel reads from the messages that wrap other messages.
    use ibc_proto::google::protobuf::Any;

    /// `cosmos.authz.v1beta1.MsgExec`
    #[derive(Clone, PartialEq, prost::Message)]
    pub struct MsgExec {
        #[prost(string, tag = "1")]
        pub grantee: String,
        #[prost(message, repeated, tag = "2")]
        pub msgs: Vec<Any>,
    }

    /// `cosmos.group.v1.MsgSubmitProposal`
    #[derive(Clone, PartialEq, prost::Message)]
    pub struct MsgSubmitProposal {
        #[prost(string, tag = "1")]
        pub group_policy_address: String,
        #[prost(string, repeated, tag = "2")]
        pub proposers: Vec<String>,
        #[prost(string, tag = "3")]
        pub metadata: String,
        #[prost(message, repeated, tag = "4")]
        pub messages: Vec<Any>,
        #[prost(int32, tag = "5")]
        pub exec: i32,
    }

    /// `cosmos.accounts.v1.MsgExecute`
    #[derive(Clone, PartialEq, prost::Message)]
    pub struct MsgExecute {
        #[prost(string, tag = "1")]
        pub sender: String,
        #[prost(string, tag = "2")]
        pub target: String,
        #[prost(message, optional, tag = "3")]
        pub message: Option<Any>,
    }

    /// `cosmos.accounts.v1.MsgExecuteBundle`: the bundled transactions are
    /// raw `TxRaw` bytes.
    #[derive(Clone, PartialEq, prost::Message)]
    pub struct MsgExecuteBundle {
        #[prost(string, tag = "1")]
        pub bundler: String,
        #[prost(bytes = "vec", repeated, tag = "2")]
        pub txs: Vec<Vec<u8>>,
    }
}

/// Every `MsgUpdateClient` among `messages`, including the ones wrapped in an
/// authz `MsgExec`, a group `MsgSubmitProposal` executed at once, or an
/// accounts `MsgExecute` / `MsgExecuteBundle`, opened up to `depth` levels
/// deep. A message that does not decode is skipped, never an error.
fn collect_update_client_msgs(
    messages: Vec<ibc_proto::google::protobuf::Any>,
    depth: usize,
    out: &mut Vec<ibc_proto::ibc::core::client::v1::MsgUpdateClient>,
) {
    use ibc_proto::ibc::core::client::v1::MsgUpdateClient as RawMsgUpdateClient;
    use prost::Message;

    for m in messages {
        match m.type_url.as_str() {
            UPDATE_CLIENT_TYPE_URL => {
                if let Ok(u) = RawMsgUpdateClient::decode(m.value.as_slice()) {
                    out.push(u);
                }
            }
            _ if depth == 0 => {}
            AUTHZ_EXEC_TYPE_URL => {
                if let Ok(exec) = wrapped::MsgExec::decode(m.value.as_slice()) {
                    collect_update_client_msgs(exec.msgs, depth - 1, out);
                }
            }
            GROUP_SUBMIT_PROPOSAL_TYPE_URL => {
                if let Ok(p) = wrapped::MsgSubmitProposal::decode(m.value.as_slice()) {
                    if p.exec == GROUP_EXEC_TRY {
                        collect_update_client_msgs(p.messages, depth - 1, out);
                    }
                }
            }
            ACCOUNTS_EXECUTE_TYPE_URL => {
                if let Ok(e) = wrapped::MsgExecute::decode(m.value.as_slice()) {
                    collect_update_client_msgs(e.message.into_iter().collect(), depth - 1, out);
                }
            }
            ACCOUNTS_EXECUTE_BUNDLE_TYPE_URL => {
                if let Ok(b) = wrapped::MsgExecuteBundle::decode(m.value.as_slice()) {
                    for tx in b.txs {
                        if let Some(msgs) = tx_messages(&tx) {
                            collect_update_client_msgs(msgs, depth - 1, out);
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

fn tx_messages(tx_bytes: &[u8]) -> Option<Vec<ibc_proto::google::protobuf::Any>> {
    use ibc_proto::cosmos::tx::v1beta1::{TxBody, TxRaw};
    use prost::Message;

    let raw = TxRaw::decode(tx_bytes).ok()?;
    Some(TxBody::decode(raw.body_bytes.as_slice()).ok()?.messages)
}

/// The header a `MsgUpdateClient` in `tx_bytes` installed for `client_id` at
/// `consensus_height`. ibc-go v10 no longer emits the header in the
/// `update_client` event, so misbehaviour detection reads it from the
/// transaction itself. The message may be at the top level or wrapped (see
/// [`collect_update_client_msgs`]).
pub fn header_from_update_client_tx(
    tx_bytes: &[u8],
    client_id: &ClientId,
    consensus_height: ICSHeight,
) -> Option<AnyHeader> {
    let mut updates = Vec::new();
    collect_update_client_msgs(
        tx_messages(tx_bytes)?,
        MAX_WRAPPED_MESSAGE_DEPTH,
        &mut updates,
    );
    updates
        .into_iter()
        .filter(|m| m.client_id == client_id.as_str())
        .filter_map(|m| m.client_message.and_then(|a| AnyHeader::try_from(a).ok()))
        .find(|h| h.height() == consensus_height)
}

// Extract the packet events from the query_txs RPC response. For any given
// packet query, there is at most one Tx matching such query. Moreover, a Tx may
// contain several events, but a single one must match the packet query.
// For example, if we're querying for the packet with sequence 3 and this packet
// was committed in some Tx along with the packet with sequence 4, the response
// will include both packets. For this reason, we iterate all packets in the Tx,
// searching for those that match (which must be a single one).
fn packet_from_tx_search_response(
    chain_id: &ChainId,
    request: &QueryPacketEventDataRequest,
    seq: Sequence,
    response: &TxResponse,
) -> Result<Option<IbcEventWithHeight>, Error> {
    let height = ICSHeight::new(chain_id.version(), u64::from(response.height))
        .map_err(|_| Error::invalid_height_no_source())?;

    if let QueryHeight::Specific(query_height) = request.height.get() {
        if height > query_height {
            return Ok(None);
        }
    }

    Ok(response
        .tx_result
        .events
        .iter()
        .find_map(|ev| filter_matching_event(ev, request, &[seq]))
        .map(|ibc_event| IbcEventWithHeight::new(ibc_event, height)))
}

/// Returns the given event wrapped in `Some` if the event data
/// is consistent with the request parameters.
/// Returns `None` otherwise.
pub fn filter_matching_event(
    event: &Event,
    request: &QueryPacketEventDataRequest,
    seqs: &[Sequence],
) -> Option<IbcEvent> {
    fn matches_packet(
        request: &QueryPacketEventDataRequest,
        seqs: Vec<Sequence>,
        packet: &Packet,
    ) -> bool {
        packet.source_port == request.source_port_id
            && packet.source_channel == request.source_channel_id
            && packet.destination_port == request.destination_port_id
            && packet.destination_channel == request.destination_channel_id
            && seqs.contains(&packet.sequence)
    }

    if event.kind != request.event_id.as_str() {
        return None;
    }

    let ibc_event = ibc_event_try_from_abci_event(event).ok()?;

    match ibc_event {
        IbcEvent::SendPacket(ref send_ev)
            if matches_packet(request, seqs.to_vec(), &send_ev.packet) =>
        {
            Some(ibc_event)
        }
        IbcEvent::WriteAcknowledgement(ref ack_ev)
            if matches_packet(request, seqs.to_vec(), &ack_ev.packet) =>
        {
            Some(ibc_event)
        }
        _ => None,
    }
}

pub async fn query_tx_response(
    rpc_client: &HttpClient,
    rpc_address: &Url,
    tx_hash: &TxHash,
) -> Result<Option<TxResponse>, Error> {
    let response = rpc_client
        .tx_search(
            tx_hash_query(&QueryTxHash(*tx_hash)),
            false,
            1,
            1, // get only the first Tx matching the query
            Order::Ascending,
        )
        .await
        .map_err(|e| Error::rpc(rpc_address.clone(), e))?;

    Ok(response.txs.into_iter().next())
}

pub fn all_ibc_events_from_tx_search_response(
    chain_id: &ChainId,
    response: TxResponse,
) -> Vec<IbcEventWithHeight> {
    let height = ICSHeight::new(chain_id.version(), u64::from(response.height)).unwrap();
    let deliver_tx_result = response.tx_result;

    if deliver_tx_result.code.is_err() {
        // We can only return a single ChainError here because at this point
        // we have lost information about how many messages were in the transaction
        vec![IbcEventWithHeight::new(
            IbcEvent::ChainError(format!(
                "deliver_tx for {} reports error: code={:?}, log={:?}",
                response.hash, deliver_tx_result.code, deliver_tx_result.log
            )),
            height,
        )]
    } else {
        let result = deliver_tx_result
            .events
            .iter()
            .flat_map(|event| events::from_tx_response_event(height, event).into_iter())
            .collect::<Vec<_>>();

        result
    }
}

#[cfg(test)]
mod qorel_tests {
    use super::*;
    use core::str::FromStr;

    /// A QoreChain devnet `MsgUpdateClient` transaction, hybrid-signed by QORel,
    /// whose `update_client` event carries no header (ibc-go v10).
    #[test]
    fn header_is_recovered_from_the_update_client_tx() {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../../tests/fixtures/qorechain-update-client-tx.json"
        ))
        .unwrap();
        let tx = hex::decode(fixture["tx_hex"].as_str().unwrap()).unwrap();
        let client_id = ClientId::from_str(fixture["client_id"].as_str().unwrap()).unwrap();
        let height = ICSHeight::from_str(fixture["consensus_height"].as_str().unwrap()).unwrap();
        assert!(!fixture["event_attributes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a == "header"));

        let header = header_from_update_client_tx(&tx, &client_id, height).expect("header");
        assert_eq!(header.height(), height);

        let other = ClientId::from_str("07-tendermint-9").unwrap();
        assert!(header_from_update_client_tx(&tx, &other, height).is_none());
        let wrong = height.increment();
        assert!(header_from_update_client_tx(&tx, &client_id, wrong).is_none());
        assert!(header_from_update_client_tx(b"garbage", &client_id, height).is_none());
    }

    use ibc_proto::cosmos::tx::v1beta1::{TxBody, TxRaw};
    use ibc_proto::google::protobuf::Any;
    use prost::Message;

    struct Fixture {
        update: Any,
        client_id: ClientId,
        height: ICSHeight,
    }

    fn fixture() -> Fixture {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../../tests/fixtures/qorechain-update-client-tx.json"
        ))
        .unwrap();
        let tx = hex::decode(fixture["tx_hex"].as_str().unwrap()).unwrap();
        let body =
            TxBody::decode(TxRaw::decode(tx.as_slice()).unwrap().body_bytes.as_slice()).unwrap();
        let update = body
            .messages
            .into_iter()
            .find(|m| m.type_url == UPDATE_CLIENT_TYPE_URL)
            .unwrap();
        Fixture {
            update,
            client_id: ClientId::from_str(fixture["client_id"].as_str().unwrap()).unwrap(),
            height: ICSHeight::from_str(fixture["consensus_height"].as_str().unwrap()).unwrap(),
        }
    }

    fn tx_with(messages: Vec<Any>) -> Vec<u8> {
        TxRaw {
            body_bytes: TxBody {
                messages,
                ..Default::default()
            }
            .encode_to_vec(),
            auth_info_bytes: vec![],
            signatures: vec![vec![0; 64]],
        }
        .encode_to_vec()
    }

    fn authz_exec(msgs: Vec<Any>) -> Any {
        Any {
            type_url: AUTHZ_EXEC_TYPE_URL.into(),
            value: wrapped::MsgExec {
                grantee: "qor1grantee".into(),
                msgs,
            }
            .encode_to_vec(),
        }
    }

    fn group_proposal(messages: Vec<Any>, exec: i32) -> Any {
        Any {
            type_url: GROUP_SUBMIT_PROPOSAL_TYPE_URL.into(),
            value: wrapped::MsgSubmitProposal {
                group_policy_address: "qor1policy".into(),
                proposers: vec!["qor1proposer".into()],
                metadata: String::new(),
                messages,
                exec,
            }
            .encode_to_vec(),
        }
    }

    fn accounts_execute(message: Any) -> Any {
        Any {
            type_url: ACCOUNTS_EXECUTE_TYPE_URL.into(),
            value: wrapped::MsgExecute {
                sender: "qor1sender".into(),
                target: "qor1account".into(),
                message: Some(message),
            }
            .encode_to_vec(),
        }
    }

    fn found(f: &Fixture, messages: Vec<Any>) -> bool {
        header_from_update_client_tx(&tx_with(messages), &f.client_id, f.height)
            .is_some_and(|h| h.height() == f.height)
    }

    #[test]
    fn header_is_recovered_from_an_authz_wrapped_update() {
        let f = fixture();
        assert!(found(&f, vec![authz_exec(vec![f.update.clone()])]));
    }

    #[test]
    fn header_is_recovered_from_a_group_proposal_executed_at_once() {
        let f = fixture();
        assert!(found(&f, vec![group_proposal(vec![f.update.clone()], 1)]));
        // A proposal that is only submitted does not update the client in this
        // transaction: its messages are not read.
        assert!(!found(&f, vec![group_proposal(vec![f.update.clone()], 0)]));
    }

    #[test]
    fn header_is_recovered_from_an_account_execute() {
        let f = fixture();
        assert!(found(&f, vec![accounts_execute(f.update.clone())]));
        let bundle = Any {
            type_url: ACCOUNTS_EXECUTE_BUNDLE_TYPE_URL.into(),
            value: wrapped::MsgExecuteBundle {
                bundler: "qor1bundler".into(),
                txs: vec![b"not a tx".to_vec(), tx_with(vec![f.update.clone()])],
            }
            .encode_to_vec(),
        };
        assert!(found(&f, vec![bundle]));
    }

    #[test]
    fn wrapped_updates_are_opened_up_to_the_depth_limit() {
        let f = fixture();
        let mut msg = f.update.clone();
        for _ in 0..MAX_WRAPPED_MESSAGE_DEPTH {
            msg = authz_exec(vec![msg]);
        }
        assert!(found(&f, vec![msg.clone()]));
        assert!(!found(&f, vec![authz_exec(vec![msg])]));
    }

    #[test]
    fn undecodable_messages_are_skipped() {
        let f = fixture();
        let junk = |type_url: &str| Any {
            type_url: type_url.into(),
            value: vec![0xff, 0xff, 0xff],
        };
        assert!(found(
            &f,
            vec![
                junk(AUTHZ_EXEC_TYPE_URL),
                junk(UPDATE_CLIENT_TYPE_URL),
                junk(GROUP_SUBMIT_PROPOSAL_TYPE_URL),
                junk(ACCOUNTS_EXECUTE_TYPE_URL),
                authz_exec(vec![junk(UPDATE_CLIENT_TYPE_URL), f.update.clone()]),
            ]
        ));
    }
}
