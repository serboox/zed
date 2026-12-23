use std::collections::{BTreeMap, HashMap};
use std::io::ErrorKind;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use anyhow::{Context as _, Result};
use async_trait::async_trait;
use bytes::{BufMut as _, Bytes, BytesMut};
use kafka_protocol::ResponseError;
use kafka_protocol::messages::fetch_request::{FetchPartition, FetchTopic};
use kafka_protocol::messages::list_offsets_request::{ListOffsetsPartition, ListOffsetsTopic};
use kafka_protocol::messages::metadata_request::MetadataRequestTopic;
use kafka_protocol::messages::{
    ApiKey, ApiVersionsRequest, ApiVersionsResponse, DescribeConfigsRequest,
    DescribeConfigsResponse, FetchRequest, FetchResponse, FindCoordinatorRequest,
    FindCoordinatorResponse, GroupId, ListGroupsRequest, ListGroupsResponse, ListOffsetsRequest,
    ListOffsetsResponse, MetadataRequest, MetadataResponse, OffsetFetchRequest,
    OffsetFetchResponse, RequestHeader, ResponseHeader, SaslAuthenticateRequest,
    SaslAuthenticateResponse, SaslHandshakeRequest, SaslHandshakeResponse, TopicName,
    describe_configs_request::DescribeConfigsResource,
};
use kafka_protocol::protocol::{Decodable, Encodable, HeaderVersion, StrBytes};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::pki_types::ServerName;

use super::auth::{Credentials, Scram};
use super::records::decode_batches;
use super::scan::{Fetched, MessageLog, Moment};
use crate::DEFAULT_APPLICATION_NAME;
use crate::connection::{ConnectionConfig, SaslMechanism};
use crate::tls::tls_connector;

const DEFAULT_PORT: u16 = 9092;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
/// How long a broker may hold a request for messages that has nothing to return.
const LONGEST_FETCH_WAIT_MILLISECONDS: i32 = 500;
/// What answers with a larger number is not a Kafka broker.
const LARGEST_REPLY: usize = 256 * 1024 * 1024;
const IDLE_CONNECTIONS_FOR_A_BROKER: usize = 8;
const ATTEMPTS: u32 = 4;
const BETWEEN_ATTEMPTS: Duration = Duration::from_millis(250);

const EARLIEST_TIMESTAMP: i64 = -2;
const LATEST_TIMESTAMP: i64 = -1;
const CONFIGURATION_OF_A_TOPIC: i8 = 2;
/// Where a setting comes from: the topic itself, and not the broker or the defaults.
const DYNAMIC_TOPIC_CONFIGURATION: i8 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct Address {
    pub(crate) host: String,
    pub(crate) port: u16,
}

impl std::fmt::Display for Address {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.host.contains(':') {
            write!(formatter, "[{}]:{}", self.host, self.port)
        } else {
            write!(formatter, "{}:{}", self.host, self.port)
        }
    }
}

/// `one:9092, two, [::1]:9093`, with `default_port` where there is none.
pub(crate) fn parse_addresses(text: &str, default_port: u16) -> Result<Vec<Address>> {
    let default_port = if default_port == 0 {
        DEFAULT_PORT
    } else {
        default_port
    };
    let mut addresses = Vec::new();
    for part in text.split([',', ';']).map(str::trim) {
        // The settings of other clients put the protocol in front.
        let part = part.rsplit_once("://").map_or(part, |(_, rest)| rest);
        if part.is_empty() {
            continue;
        }
        let (host, port) = if let Some(rest) = part.strip_prefix('[') {
            let (host, port) = rest
                .split_once(']')
                .with_context(|| format!("`{part}` has no closing bracket"))?;
            (host, port.strip_prefix(':'))
        } else if part.matches(':').count() == 1 {
            part.split_once(':')
                .map_or((part, None), |(host, port)| (host, Some(port)))
        } else {
            (part, None)
        };
        let port = match port {
            Some(port) => port
                .parse::<u16>()
                .with_context(|| format!("`{part}` does not end with a port"))?,
            None => default_port,
        };
        if host.is_empty() {
            anyhow::bail!("`{part}` has no host");
        }
        addresses.push(Address {
            host: host.to_string(),
            port,
        });
    }
    if addresses.is_empty() {
        anyhow::bail!("Enter the address of at least one broker: host:port, host:port");
    }
    Ok(addresses)
}

/// A request that this client is able to send. There is one for each question it
/// asks, and none that writes: producing, committing, creating and deleting are
/// not in the list, so nothing here can do them by mistake.
pub(crate) trait Question: Encodable + HeaderVersion + Send + Sync {
    const KEY: ApiKey;
    /// The versions whose fields are used here, the lowest and the highest.
    const SPOKEN: (i16, i16);
    type Answer: Decodable + HeaderVersion + Send;
}

macro_rules! questions {
    ($($request:ty => $response:ty, $key:ident, $lowest:literal..=$highest:literal;)*) => {
        $(impl Question for $request {
            const KEY: ApiKey = ApiKey::$key;
            const SPOKEN: (i16, i16) = ($lowest, $highest);
            type Answer = $response;
        })*
    };
}

// The highest versions stop where topics lose their names (`Fetch` 13) or where
// one request asks about several groups at once.
questions! {
    ApiVersionsRequest => ApiVersionsResponse, ApiVersions, 0..=0;
    SaslHandshakeRequest => SaslHandshakeResponse, SaslHandshake, 1..=1;
    SaslAuthenticateRequest => SaslAuthenticateResponse, SaslAuthenticate, 0..=2;
    MetadataRequest => MetadataResponse, Metadata, 4..=9;
    ListOffsetsRequest => ListOffsetsResponse, ListOffsets, 1..=5;
    FetchRequest => FetchResponse, Fetch, 4..=11;
    DescribeConfigsRequest => DescribeConfigsResponse, DescribeConfigs, 1..=4;
    ListGroupsRequest => ListGroupsResponse, ListGroups, 0..=4;
    FindCoordinatorRequest => FindCoordinatorResponse, FindCoordinator, 0..=3;
    OffsetFetchRequest => OffsetFetchResponse, OffsetFetch, 2..=7;
}

/// The broker answered, and with a refusal.
#[derive(Debug)]
struct Refused {
    error: ResponseError,
    what: String,
}

impl std::fmt::Display for Refused {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let advice = match self.error {
            ResponseError::UnknownTopicOrPartition => {
                "there is no such topic, or this user is not allowed to see it"
            }
            ResponseError::TopicAuthorizationFailed => "this user is not allowed to read the topic",
            ResponseError::GroupAuthorizationFailed => {
                "this user is not allowed to see the consumer group"
            }
            ResponseError::ClusterAuthorizationFailed => {
                "this user is not allowed to ask about the cluster"
            }
            ResponseError::LeaderNotAvailable | ResponseError::NotLeaderOrFollower => {
                "the partition has no leader at the moment"
            }
            _ => {
                return write!(
                    formatter,
                    "{}: {} (Kafka's error {})",
                    self.what,
                    self.error,
                    self.error.code()
                );
            }
        };
        write!(
            formatter,
            "{}: {advice} (Kafka's error {})",
            self.what,
            self.error.code()
        )
    }
}

impl std::error::Error for Refused {}

fn accepted(code: i16, what: impl FnOnce() -> String) -> Result<()> {
    match ResponseError::try_from_code(code) {
        None => Ok(()),
        Some(error) => Err(Refused {
            error,
            what: what(),
        }
        .into()),
    }
}

/// A partition moves to another broker now and then, and the first request after
/// that goes to the old one.
fn is_worth_repeating(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<Refused>()
        .is_some_and(|refused| refused.error.is_retriable())
}

trait Channel: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> Channel for T {}

struct Connection {
    channel: Box<dyn Channel>,
    /// The versions of each request that this broker takes.
    versions: HashMap<i16, (i16, i16)>,
    last_number: i32,
}

impl Connection {
    async fn open(address: &Address, security: &Security) -> Result<Self> {
        let stream = TcpStream::connect((address.host.as_str(), address.port))
            .await
            .with_context(|| format!("Cannot connect to {address}"))?;
        stream.set_nodelay(true)?;
        let channel: Box<dyn Channel> = match &security.tls {
            None => Box::new(stream),
            Some(connector) => {
                let name = ServerName::try_from(address.host.clone())
                    .with_context(|| format!("`{}` cannot be a server name", address.host))?;
                Box::new(connector.connect(name, stream).await.with_context(|| {
                    format!("The TLS handshake with {address} failed. Does this port speak TLS?")
                })?)
            }
        };
        let mut connection = Self {
            channel,
            versions: HashMap::new(),
            last_number: 0,
        };
        let versions = connection
            .ask(&ApiVersionsRequest::default())
            .await
            .with_context(|| {
                let advice = if security.tls.is_none() {
                    ". The port may want TLS: choose an SSL mode"
                } else {
                    ""
                };
                format!("{address} did not answer as a Kafka broker does{advice}")
            })?;
        accepted(versions.error_code, || {
            format!("{address} did not say what it can do")
        })?;
        connection.versions = versions
            .api_keys
            .iter()
            .map(|api| (api.api_key, (api.min_version, api.max_version)))
            .collect();
        if let Some(credentials) = &security.credentials {
            connection
                .log_in(credentials)
                .await
                .with_context(|| format!("Cannot log in to {address}"))?;
        }
        Ok(connection)
    }

    async fn log_in(&mut self, credentials: &Credentials) -> Result<()> {
        let name = credentials
            .mechanism
            .name()
            .context("No way of logging in is chosen")?;
        let handshake = self
            .ask(&SaslHandshakeRequest::default().with_mechanism(StrBytes::from_static_str(name)))
            .await?;
        if handshake.error_code != 0 {
            let offered: Vec<&str> = handshake
                .mechanisms
                .iter()
                .map(|mechanism| mechanism.as_str())
                .collect();
            if offered.is_empty() {
                anyhow::bail!(
                    "This port lets everybody in without a password. Choose no SASL mechanism"
                );
            }
            anyhow::bail!(
                "The broker does not take {name}. It takes {}",
                offered.join(", ")
            );
        }
        if credentials.mechanism == SaslMechanism::Plain {
            self.prove(credentials.plain_message()).await?;
            return Ok(());
        }
        let scram = Scram::new(credentials)?;
        let challenge = self.prove(scram.first_message().into_bytes()).await?;
        let proof = scram.prove(&challenge)?;
        let verdict = self.prove(proof.message.clone().into_bytes()).await?;
        proof.check(&verdict)
    }

    async fn prove(&mut self, message: Vec<u8>) -> Result<Bytes> {
        let answer = self
            .ask(&SaslAuthenticateRequest::default().with_auth_bytes(message.into()))
            .await?;
        if answer.error_code != 0 {
            let reason = answer
                .error_message
                .as_ref()
                .map_or("no reason was given", |message| message.as_str());
            anyhow::bail!("The broker refused the user name or the password: {reason}");
        }
        Ok(answer.auth_bytes)
    }

    fn version_for<Q: Question>(&self) -> Result<i16> {
        // What a broker takes is not known until it has answered this one, whose
        // first version all of them take.
        if self.versions.is_empty() {
            return Ok(Q::SPOKEN.0);
        }
        let (lowest, highest) = Q::SPOKEN;
        let (broker_lowest, broker_highest) = self
            .versions
            .get(&(Q::KEY as i16))
            .copied()
            .with_context(|| format!("This broker does not know the request {:?}", Q::KEY))?;
        let version = highest.min(broker_highest);
        if version < lowest.max(broker_lowest) {
            anyhow::bail!(
                "This broker takes the request {:?} in versions {broker_lowest} to {broker_highest}, and this client speaks {lowest} to {highest}",
                Q::KEY
            );
        }
        Ok(version)
    }

    async fn ask<Q: Question>(&mut self, question: &Q) -> Result<Q::Answer> {
        let version = self.version_for::<Q>()?;
        self.last_number = self.last_number.wrapping_add(1);
        let header = RequestHeader::default()
            .with_request_api_key(Q::KEY as i16)
            .with_request_api_version(version)
            .with_correlation_id(self.last_number)
            .with_client_id(Some(StrBytes::from_static_str(DEFAULT_APPLICATION_NAME)));
        let mut body = BytesMut::new();
        header.encode(&mut body, Q::header_version(version))?;
        question.encode(&mut body, version)?;
        let mut frame = BytesMut::with_capacity(body.len() + size_of::<i32>());
        frame.put_i32(i32::try_from(body.len()).context("The request is too long")?);
        frame.extend_from_slice(&body);
        self.channel.write_all(&frame).await?;
        self.channel.flush().await?;

        let length = self.channel.read_i32().await.map_err(|error| {
            let was_closed = error.kind() == ErrorKind::UnexpectedEof;
            let error = anyhow::Error::new(error);
            if was_closed {
                error.context("The broker closed the connection instead of answering")
            } else {
                error
            }
        })?;
        let length = usize::try_from(length)
            .ok()
            .filter(|length| *length <= LARGEST_REPLY)
            .context("What came back is not a reply of a Kafka broker")?;
        let mut reply = vec![0; length];
        self.channel.read_exact(&mut reply).await?;
        let mut reply = Bytes::from(reply);
        let header = ResponseHeader::decode(&mut reply, Q::Answer::header_version(version))?;
        if header.correlation_id != self.last_number {
            anyhow::bail!("The broker answered another request than the one that was sent");
        }
        Q::Answer::decode(&mut reply, version)
            .with_context(|| format!("Cannot read the reply to {:?}", Q::KEY))
    }
}

pub(crate) struct Security {
    tls: Option<TlsConnector>,
    credentials: Option<Credentials>,
}

impl Security {
    pub(crate) fn new(config: &ConnectionConfig) -> Result<Self> {
        let credentials = (config.sasl_mechanism != SaslMechanism::None).then(|| Credentials {
            mechanism: config.sasl_mechanism,
            username: config.username.clone(),
            password: config.password.clone(),
        });
        Ok(Self {
            tls: tls_connector(config)?,
            credentials,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PartitionInfo {
    pub(crate) id: i32,
    /// Below zero while the partition has none.
    pub(crate) leader: i32,
    pub(crate) replicas: Vec<i32>,
    pub(crate) in_sync: Vec<i32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TopicInfo {
    pub(crate) name: String,
    pub(crate) is_internal: bool,
    pub(crate) partitions: Vec<PartitionInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Setting {
    pub(crate) name: String,
    /// `None` for a secret, which the brokers do not tell.
    pub(crate) value: Option<String>,
    pub(crate) is_set_on_the_topic: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ConsumerGroup {
    pub(crate) name: String,
    pub(crate) state: String,
    pub(crate) protocol_type: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CommittedOffset {
    pub(crate) topic: String,
    pub(crate) partition: i32,
    pub(crate) offset: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Destination {
    /// Whichever of the addresses in the settings answers.
    Anyone,
    Broker(i32),
}

pub(crate) struct Cluster {
    bootstrap: Vec<Address>,
    /// The one in `bootstrap` that answered last.
    answering: AtomicUsize,
    security: Security,
    /// Where the brokers say they are.
    brokers: Mutex<BTreeMap<i32, Address>>,
    topics: Mutex<HashMap<String, Arc<TopicInfo>>>,
    idle: Mutex<HashMap<Address, Vec<Connection>>>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn text(name: &str) -> StrBytes {
    StrBytes::from_string(name.to_string())
}

impl Cluster {
    pub(crate) fn new(bootstrap: Vec<Address>, security: Security) -> Self {
        Self {
            bootstrap,
            answering: AtomicUsize::new(0),
            security,
            brokers: Mutex::new(BTreeMap::new()),
            topics: Mutex::new(HashMap::new()),
            idle: Mutex::new(HashMap::new()),
        }
    }

    pub(crate) fn broker_addresses(&self) -> BTreeMap<i32, Address> {
        lock(&self.brokers).clone()
    }

    async fn ask<Q: Question>(&self, whom: Destination, question: &Q) -> Result<Q::Answer> {
        let broker = match whom {
            Destination::Broker(broker) => broker,
            Destination::Anyone => return self.ask_anyone(question).await,
        };
        let (advertised, is_the_only_one) = {
            let brokers = lock(&self.brokers);
            (brokers.get(&broker).cloned(), brokers.len() == 1)
        };
        // The only broker of a cluster is the one that answered already, whatever
        // it says about its address. In a container or behind a tunnel that is
        // often an address that nobody outside can reach.
        if is_the_only_one {
            return self.ask_anyone(question).await;
        }
        let advertised = advertised
            .with_context(|| format!("The cluster does not say where broker {broker} is"))?;
        self.ask_at(&advertised, question)
            .await
            .map_err(|failure| match failure {
                Failure::Unreachable(error) => error.context(unreachable_broker(
                    broker,
                    &advertised,
                    &self.answering_address(),
                )),
                Failure::Other(error) => error,
            })
    }

    fn answering_address(&self) -> String {
        self.bootstrap
            .get(self.answering.load(Ordering::Relaxed))
            .map(Address::to_string)
            .unwrap_or_default()
    }

    async fn ask_anyone<Q: Question>(&self, question: &Q) -> Result<Q::Answer> {
        let first = self.answering.load(Ordering::Relaxed);
        let mut problems: Vec<anyhow::Error> = Vec::new();
        for step in 0..self.bootstrap.len() {
            let index = (first + step) % self.bootstrap.len();
            let Some(address) = self.bootstrap.get(index) else {
                continue;
            };
            match self.ask_at(address, question).await {
                Ok(answer) => {
                    self.answering.store(index, Ordering::Relaxed);
                    return Ok(answer);
                }
                Err(Failure::Unreachable(error) | Failure::Other(error)) => problems.push(error),
            }
        }
        let last = problems
            .pop()
            .context("There is no address of a broker to connect to")?;
        if problems.is_empty() {
            return Err(last);
        }
        let others: Vec<String> = problems
            .iter()
            .map(|problem| format!("{problem:#}"))
            .collect();
        Err(last.context(format!(
            "None of the brokers answered ({})",
            others.join("; ")
        )))
    }

    async fn ask_at<Q: Question>(
        &self,
        address: &Address,
        question: &Q,
    ) -> Result<Q::Answer, Failure> {
        loop {
            let idle = lock(&self.idle).get_mut(address).and_then(Vec::pop);
            let was_idle = idle.is_some();
            let mut connection = match idle {
                Some(connection) => connection,
                None => {
                    let opened = Connection::open(address, &self.security);
                    match tokio::time::timeout(CONNECT_TIMEOUT, opened).await {
                        Ok(Ok(connection)) => connection,
                        Ok(Err(error)) => return Err(Failure::Unreachable(error)),
                        Err(_) => {
                            return Err(Failure::Unreachable(anyhow::anyhow!(
                                "Connecting to {address} timed out after {} seconds",
                                CONNECT_TIMEOUT.as_secs()
                            )));
                        }
                    }
                }
            };
            match tokio::time::timeout(REQUEST_TIMEOUT, connection.ask(question)).await {
                Ok(Ok(answer)) => {
                    let mut idle = lock(&self.idle);
                    let connections = idle.entry(address.clone()).or_default();
                    if connections.len() < IDLE_CONNECTIONS_FOR_A_BROKER {
                        connections.push(connection);
                    }
                    return Ok(answer);
                }
                // The brokers close what was idle for some minutes, and a question
                // does no harm when it is asked twice.
                Ok(Err(error)) if was_idle => {
                    log::debug!("an idle connection to {address} was closed: {error:#}");
                }
                Ok(Err(error)) => {
                    return Err(Failure::Other(
                        error.context(format!("The request to {address} failed")),
                    ));
                }
                Err(_) => {
                    return Err(Failure::Other(anyhow::anyhow!(
                        "{address} did not answer: the request timed out after {} seconds",
                        REQUEST_TIMEOUT.as_secs()
                    )));
                }
            }
        }
    }

    /// Everything the cluster says about itself, or about some of its topics.
    pub(crate) async fn topics(&self, names: Option<&[&str]>) -> Result<Vec<TopicInfo>> {
        // Asking about a topic creates it on a broker that is set up to do so,
        // unless the question says not to.
        let request = MetadataRequest::default()
            .with_allow_auto_topic_creation(false)
            .with_topics(names.map(|names| {
                names
                    .iter()
                    .map(|name| {
                        MetadataRequestTopic::default().with_name(Some(TopicName(text(name))))
                    })
                    .collect()
            }));
        let answer = self.ask(Destination::Anyone, &request).await?;
        let brokers: BTreeMap<i32, Address> = answer
            .brokers
            .iter()
            .filter_map(|broker| {
                let address = Address {
                    host: broker.host.to_string(),
                    port: u16::try_from(broker.port).ok()?,
                };
                Some((broker.node_id.0, address))
            })
            .collect();
        if !brokers.is_empty() {
            *lock(&self.brokers) = brokers;
        }
        let mut topics = Vec::new();
        for topic in answer.topics {
            let name = topic
                .name
                .as_ref()
                .map(|name| name.to_string())
                .unwrap_or_default();
            if names.is_some() {
                accepted(topic.error_code, || {
                    format!("Cannot read the topic `{name}`")
                })?;
            } else if topic.error_code != 0 {
                log::warn!("the topic {name} is not well: error {}", topic.error_code);
            }
            let mut partitions: Vec<PartitionInfo> = topic
                .partitions
                .iter()
                .map(|partition| PartitionInfo {
                    id: partition.partition_index,
                    leader: partition.leader_id.0,
                    replicas: partition.replica_nodes.iter().map(|node| node.0).collect(),
                    in_sync: partition.isr_nodes.iter().map(|node| node.0).collect(),
                })
                .collect();
            partitions.sort_by_key(|partition| partition.id);
            topics.push(TopicInfo {
                name,
                is_internal: topic.is_internal,
                partitions,
            });
        }
        topics.sort_by(|left, right| left.name.cmp(&right.name));
        Ok(topics)
    }

    pub(crate) async fn topic(&self, name: &str) -> Result<Arc<TopicInfo>> {
        let topic = self
            .topics(Some(&[name]))
            .await?
            .into_iter()
            .next()
            .with_context(|| format!("The cluster said nothing about the topic `{name}`"))?;
        let topic = Arc::new(topic);
        lock(&self.topics).insert(name.to_string(), topic.clone());
        Ok(topic)
    }

    async fn known_topic(&self, name: &str) -> Result<Arc<TopicInfo>> {
        let known = lock(&self.topics).get(name).cloned();
        match known {
            Some(topic) => Ok(topic),
            None => self.topic(name).await,
        }
    }

    async fn leader(&self, topic: &str, partition: i32) -> Result<i32> {
        let topic_info = self.known_topic(topic).await?;
        let leader = topic_info
            .partitions
            .iter()
            .find(|found| found.id == partition)
            .map(|found| found.leader)
            .with_context(|| format!("The topic `{topic}` has no partition {partition}"))?;
        if leader < 0 {
            return Err(Refused {
                error: ResponseError::LeaderNotAvailable,
                what: format!("Cannot read partition {partition} of `{topic}`"),
            }
            .into());
        }
        Ok(leader)
    }

    /// Decides after a failure whether to try once more, and forgets what may be
    /// out of date about the topic if so.
    async fn prepare_to_repeat(
        &self,
        attempt: u32,
        topic: &str,
        error: anyhow::Error,
    ) -> Result<()> {
        if attempt >= ATTEMPTS || !is_worth_repeating(&error) {
            return Err(error);
        }
        log::debug!("asking about {topic} again: {error:#}");
        lock(&self.topics).remove(topic);
        tokio::time::sleep(BETWEEN_ATTEMPTS * attempt).await;
        Ok(())
    }

    async fn ask_for_offsets(
        &self,
        topic: &str,
        partitions: &[i32],
        timestamp: i64,
    ) -> Result<BTreeMap<i32, i64>> {
        let mut by_leader: BTreeMap<i32, Vec<i32>> = BTreeMap::new();
        for partition in partitions {
            by_leader
                .entry(self.leader(topic, *partition).await?)
                .or_default()
                .push(*partition);
        }
        let answers = by_leader
            .into_iter()
            .map(|(leader, partitions)| async move {
                let partitions = partitions
                    .into_iter()
                    .map(|partition| {
                        ListOffsetsPartition::default()
                            .with_partition_index(partition)
                            .with_timestamp(timestamp)
                    })
                    .collect();
                let request = ListOffsetsRequest::default()
                    .with_replica_id((-1).into())
                    .with_topics(vec![
                        ListOffsetsTopic::default()
                            .with_name(TopicName(text(topic)))
                            .with_partitions(partitions),
                    ]);
                self.ask(Destination::Broker(leader), &request).await
            });
        let mut offsets = BTreeMap::new();
        for answer in futures::future::try_join_all(answers).await? {
            for partition in answer.topics.iter().flat_map(|topic| &topic.partitions) {
                accepted(partition.error_code, || {
                    format!(
                        "Cannot find the offsets of partition {} of `{topic}`",
                        partition.partition_index
                    )
                })?;
                if partition.offset >= 0 {
                    offsets.insert(partition.partition_index, partition.offset);
                }
            }
        }
        Ok(offsets)
    }

    async fn ask_for_messages(
        &self,
        topic: &str,
        partition: i32,
        offset: i64,
        max_bytes: i32,
    ) -> Result<Fetched> {
        let leader = self.leader(topic, partition).await?;
        let request = FetchRequest::default()
            .with_replica_id((-1).into())
            .with_max_wait_ms(LONGEST_FETCH_WAIT_MILLISECONDS)
            .with_min_bytes(1)
            .with_max_bytes(max_bytes)
            .with_topics(vec![
                FetchTopic::default()
                    .with_topic(TopicName(text(topic)))
                    .with_partitions(vec![
                        FetchPartition::default()
                            .with_partition(partition)
                            .with_fetch_offset(offset)
                            .with_partition_max_bytes(max_bytes),
                    ]),
            ]);
        let answer = self.ask(Destination::Broker(leader), &request).await?;
        accepted(answer.error_code, || format!("Cannot read `{topic}`"))?;
        let Some(data) = answer
            .responses
            .into_iter()
            .flat_map(|topic| topic.partitions)
            .find(|data| data.partition_index == partition)
        else {
            anyhow::bail!("The broker said nothing about partition {partition} of `{topic}`");
        };
        // The oldest messages may have been deleted since the scan began.
        let was_deleted =
            ResponseError::try_from_code(data.error_code) == Some(ResponseError::OffsetOutOfRange);
        if was_deleted {
            let start = self
                .ask_for_offsets(topic, &[partition], EARLIEST_TIMESTAMP)
                .await?;
            return Ok(Fetched {
                next_offset: start
                    .get(&partition)
                    .copied()
                    .filter(|start| *start > offset),
                ..Fetched::default()
            });
        }
        accepted(data.error_code, || {
            format!("Cannot read partition {partition} of `{topic}`")
        })?;
        let records = data.records.unwrap_or_default();
        let bytes = records.len() as u64;
        let decoded = decode_batches(records, partition)?;
        Ok(Fetched {
            messages: decoded.messages,
            next_offset: decoded.next_offset,
            bytes,
        })
    }

    pub(crate) async fn settings(&self, topic: &str) -> Result<Vec<Setting>> {
        let request = DescribeConfigsRequest::default().with_resources(vec![
            DescribeConfigsResource::default()
                .with_resource_type(CONFIGURATION_OF_A_TOPIC)
                .with_resource_name(text(topic))
                .with_configuration_keys(None),
        ]);
        let answer = self.ask(Destination::Anyone, &request).await?;
        let mut settings = Vec::new();
        for result in answer.results {
            accepted(result.error_code, || {
                format!("Cannot read the configuration of `{topic}`")
            })?;
            settings.extend(result.configs.into_iter().map(|setting| Setting {
                name: setting.name.to_string(),
                value: setting.value.as_ref().map(|value| value.to_string()),
                is_set_on_the_topic: setting.config_source == DYNAMIC_TOPIC_CONFIGURATION,
            }));
        }
        settings.sort_by(|left, right| left.name.cmp(&right.name));
        Ok(settings)
    }

    /// Each broker knows the groups it coordinates, so all of them are asked.
    pub(crate) async fn consumer_groups(&self) -> Result<Vec<ConsumerGroup>> {
        let brokers: Vec<i32> = lock(&self.brokers).keys().copied().collect();
        let request = ListGroupsRequest::default();
        let answers = futures::future::try_join_all(
            brokers
                .into_iter()
                .map(|broker| self.ask(Destination::Broker(broker), &request)),
        )
        .await?;
        let mut groups = Vec::new();
        for answer in answers {
            accepted(answer.error_code, || {
                "Cannot list the consumer groups".to_string()
            })?;
            groups.extend(answer.groups.into_iter().map(|group| ConsumerGroup {
                name: group.group_id.to_string(),
                state: group.group_state.to_string(),
                protocol_type: group.protocol_type.to_string(),
            }));
        }
        groups.sort_by(|left, right| left.name.cmp(&right.name));
        Ok(groups)
    }

    /// What a group has read up to, as it last said itself.
    pub(crate) async fn committed_offsets(&self, group: &str) -> Result<Vec<CommittedOffset>> {
        let mut attempt = 0;
        loop {
            attempt += 1;
            match self.ask_for_committed_offsets(group).await {
                Ok(offsets) => return Ok(offsets),
                Err(error) if attempt < ATTEMPTS && is_worth_repeating(&error) => {
                    tokio::time::sleep(BETWEEN_ATTEMPTS * attempt).await;
                }
                Err(error) => return Err(error),
            }
        }
    }

    async fn ask_for_committed_offsets(&self, group: &str) -> Result<Vec<CommittedOffset>> {
        let refusal = || format!("Cannot read the offsets of the consumer group `{group}`");
        let coordinator = self
            .ask(
                Destination::Anyone,
                &FindCoordinatorRequest::default().with_key(text(group)),
            )
            .await?;
        accepted(coordinator.error_code, refusal)?;
        let request = OffsetFetchRequest::default()
            .with_group_id(GroupId(text(group)))
            .with_topics(None);
        let answer = self
            .ask(Destination::Broker(coordinator.node_id.0), &request)
            .await?;
        accepted(answer.error_code, refusal)?;
        let mut offsets = Vec::new();
        for topic in &answer.topics {
            for partition in &topic.partitions {
                accepted(partition.error_code, refusal)?;
                if partition.committed_offset >= 0 {
                    offsets.push(CommittedOffset {
                        topic: topic.name.to_string(),
                        partition: partition.partition_index,
                        offset: partition.committed_offset,
                    });
                }
            }
        }
        offsets.sort_by(|left, right| {
            (&left.topic, left.partition).cmp(&(&right.topic, right.partition))
        });
        Ok(offsets)
    }
}

enum Failure {
    /// Nothing was sent: the broker is not there, or did not let us in.
    Unreachable(anyhow::Error),
    Other(anyhow::Error),
}

fn unreachable_broker(broker: i32, advertised: &Address, answering: &str) -> String {
    format!(
        "Broker {broker} calls itself {advertised} (its advertised listener), and this machine cannot connect there, although {answering} answers. \
         The messages are on that broker, so it has to be reachable under that very address: set `advertised.listeners` of the broker to an address this machine can reach, make the name resolve here, or forward that port"
    )
}

#[async_trait]
impl MessageLog for Cluster {
    async fn partitions(&self, topic: &str) -> Result<Vec<i32>> {
        let topic = self.topic(topic).await?;
        Ok(topic
            .partitions
            .iter()
            .map(|partition| partition.id)
            .collect())
    }

    async fn offsets(
        &self,
        topic: &str,
        partitions: &[i32],
        moment: Moment,
    ) -> Result<BTreeMap<i32, i64>> {
        let timestamp = match moment {
            Moment::Earliest => EARLIEST_TIMESTAMP,
            Moment::Latest => LATEST_TIMESTAMP,
            Moment::At(time) => time,
        };
        let mut attempt = 0;
        loop {
            attempt += 1;
            match self.ask_for_offsets(topic, partitions, timestamp).await {
                Ok(offsets) => return Ok(offsets),
                Err(error) => self.prepare_to_repeat(attempt, topic, error).await?,
            }
        }
    }

    async fn fetch(
        &self,
        topic: &str,
        partition: i32,
        offset: i64,
        max_bytes: i32,
    ) -> Result<Fetched> {
        let mut attempt = 0;
        loop {
            attempt += 1;
            match self
                .ask_for_messages(topic, partition, offset, max_bytes)
                .await
            {
                Ok(fetched) => return Ok(fetched),
                Err(error) => self.prepare_to_repeat(attempt, topic, error).await?,
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use kafka_protocol::messages::create_topics_request::{CreatableTopic, CreatableTopicConfig};
    use kafka_protocol::messages::fetch_response::{FetchableTopicResponse, PartitionData};
    use kafka_protocol::messages::list_offsets_response::{
        ListOffsetsPartitionResponse, ListOffsetsTopicResponse,
    };
    use kafka_protocol::messages::metadata_response::{
        MetadataResponseBroker, MetadataResponsePartition, MetadataResponseTopic,
    };
    use kafka_protocol::messages::produce_request::{PartitionProduceData, TopicProduceData};
    use kafka_protocol::messages::{
        CreateTopicsRequest, CreateTopicsResponse, DeleteTopicsRequest, DeleteTopicsResponse,
        ProduceRequest, ProduceResponse, api_versions_response::ApiVersion,
    };
    use kafka_protocol::records::Compression;
    use tokio::net::TcpListener;

    use super::super::records::Message;
    use super::super::records::tests::{encode, message};
    use super::*;

    // Only the tests can write, and only to fill the topics that they create.
    questions! {
        CreateTopicsRequest => CreateTopicsResponse, CreateTopics, 2..=4;
        DeleteTopicsRequest => DeleteTopicsResponse, DeleteTopics, 1..=3;
        ProduceRequest => ProduceResponse, Produce, 3..=7;
    }

    pub(crate) async fn create_topic(
        cluster: &Cluster,
        name: &str,
        partitions: i32,
        settings: &[(&str, &str)],
    ) -> Result<()> {
        let settings = settings
            .iter()
            .map(|(name, value)| {
                CreatableTopicConfig::default()
                    .with_name(text(name))
                    .with_value(Some(text(value)))
            })
            .collect();
        let request = CreateTopicsRequest::default()
            .with_timeout_ms(30_000)
            .with_topics(vec![
                CreatableTopic::default()
                    .with_name(TopicName(text(name)))
                    .with_num_partitions(partitions)
                    .with_replication_factor(1)
                    .with_configs(settings),
            ]);
        let answer = cluster.ask(Destination::Anyone, &request).await?;
        for topic in &answer.topics {
            accepted(topic.error_code, || format!("Cannot create {name}"))?;
        }
        Ok(())
    }

    pub(crate) async fn delete_topic(cluster: &Cluster, name: &str) -> Result<()> {
        let request = DeleteTopicsRequest::default()
            .with_timeout_ms(30_000)
            .with_topic_names(vec![TopicName(text(name))]);
        cluster.ask(Destination::Anyone, &request).await?;
        Ok(())
    }

    pub(crate) async fn produce(
        cluster: &Cluster,
        topic: &str,
        partition: i32,
        batch: Bytes,
    ) -> Result<()> {
        let request = ProduceRequest::default()
            .with_acks(-1)
            .with_timeout_ms(30_000)
            .with_topic_data(vec![
                TopicProduceData::default()
                    .with_name(TopicName(text(topic)))
                    .with_partition_data(vec![
                        PartitionProduceData::default()
                            .with_index(partition)
                            .with_records(Some(batch)),
                    ]),
            ]);
        let leader = cluster.leader(topic, partition).await?;
        let answer = cluster.ask(Destination::Broker(leader), &request).await?;
        for partition in answer
            .responses
            .iter()
            .flat_map(|topic| &topic.partition_responses)
        {
            accepted(partition.error_code, || format!("Cannot fill {topic}"))?;
        }
        Ok(())
    }

    #[test]
    fn addresses_are_read_with_and_without_ports() {
        let shown = |text: &str, port: u16| -> Vec<String> {
            parse_addresses(text, port)
                .expect(text)
                .iter()
                .map(Address::to_string)
                .collect()
        };
        assert_eq!(shown("localhost", 9092), ["localhost:9092"]);
        assert_eq!(
            shown(" one:1, two ,three:3,", 9094),
            ["one:1", "two:9094", "three:3"]
        );
        assert_eq!(shown("SASL_SSL://one:9093", 1), ["one:9093"]);
        assert_eq!(
            shown("[::1]:9093,[::2],::3", 7),
            ["[::1]:9093", "[::2]:7", "[::3]:7"]
        );
        assert_eq!(shown("one", 0), ["one:9092"]);
        for text in ["", " , ", "one:port", "one:99999", ":9092", "[::1"] {
            assert!(parse_addresses(text, 9092).is_err(), "{text}");
        }
    }

    fn framed<A: Encodable + HeaderVersion>(answer: &A, version: i16, number: i32) -> Vec<u8> {
        let mut body = BytesMut::new();
        ResponseHeader::default()
            .with_correlation_id(number)
            .encode(&mut body, A::header_version(version))
            .expect("the header is written");
        answer
            .encode(&mut body, version)
            .expect("the answer is written");
        let mut frame = (body.len() as i32).to_be_bytes().to_vec();
        frame.extend_from_slice(&body);
        frame
    }

    /// A broker of one topic `t` with one partition, which knows just enough of the
    /// protocol for a scan. It says that brokers are at `advertised`, and keeps
    /// count of what it was asked.
    #[derive(Clone)]
    struct FakeBroker {
        advertised: Vec<Address>,
        messages: Vec<Message>,
        takes_password: bool,
        asked: Arc<Mutex<Vec<i16>>>,
    }

    impl FakeBroker {
        fn new(advertised: Vec<Address>) -> Self {
            Self {
                advertised,
                messages: (0..5)
                    .map(|offset| message(offset, None, Some(&format!("v{offset}"))))
                    .collect(),
                takes_password: true,
                asked: Arc::default(),
            }
        }

        async fn listen(self) -> Address {
            let listener = TcpListener::bind(("127.0.0.1", 0)).await.expect("a port");
            let port = listener.local_addr().expect("an address").port();
            tokio::spawn(async move {
                while let Ok((stream, _)) = listener.accept().await {
                    tokio::spawn(self.clone().serve(stream));
                }
            });
            Address {
                host: "127.0.0.1".to_string(),
                port,
            }
        }

        async fn serve(self, mut stream: TcpStream) {
            while let Ok(length) = stream.read_i32().await {
                let mut request = vec![0; length as usize];
                if stream.read_exact(&mut request).await.is_err() {
                    return;
                }
                let mut request = Bytes::from(request);
                let key = i16::from_be_bytes([request[0], request[1]]);
                let version = i16::from_be_bytes([request[2], request[3]]);
                let number = i32::from_be_bytes([request[4], request[5], request[6], request[7]]);
                self.asked.lock().expect("not poisoned").push(key);
                let reply = self.answer(key, version, number, &mut request);
                if stream.write_all(&reply).await.is_err() {
                    return;
                }
            }
        }

        fn answer(&self, key: i16, version: i16, number: i32, request: &mut Bytes) -> Vec<u8> {
            let partitions = vec![
                MetadataResponsePartition::default()
                    .with_leader_id(1.into())
                    .with_replica_nodes(vec![1.into()]),
            ];
            match ApiKey::try_from(key).expect("a known request") {
                ApiKey::ApiVersions => {
                    let versions = [
                        ApiKey::ApiVersions,
                        ApiKey::Metadata,
                        ApiKey::Fetch,
                        ApiKey::ListOffsets,
                        ApiKey::SaslHandshake,
                        ApiKey::SaslAuthenticate,
                    ];
                    let versions = versions
                        .into_iter()
                        .map(|key| {
                            ApiVersion::default()
                                .with_api_key(key as i16)
                                .with_min_version(0)
                                .with_max_version(20)
                        })
                        .collect();
                    framed(
                        &ApiVersionsResponse::default().with_api_keys(versions),
                        version,
                        number,
                    )
                }
                ApiKey::SaslHandshake => {
                    let answer =
                        SaslHandshakeResponse::default().with_mechanisms(vec![text("PLAIN")]);
                    framed(&answer, version, number)
                }
                ApiKey::SaslAuthenticate => {
                    let answer = if self.takes_password {
                        SaslAuthenticateResponse::default()
                    } else {
                        SaslAuthenticateResponse::default()
                            .with_error_code(58)
                            .with_error_message(Some(text("wrong password")))
                    };
                    framed(&answer, version, number)
                }
                ApiKey::Metadata => {
                    let brokers = self
                        .advertised
                        .iter()
                        .zip(1_i32..)
                        .map(|(address, id)| {
                            MetadataResponseBroker::default()
                                .with_node_id(id.into())
                                .with_host(text(&address.host))
                                .with_port(i32::from(address.port))
                        })
                        .collect();
                    let topic = MetadataResponseTopic::default()
                        .with_name(Some(TopicName(text("t"))))
                        .with_partitions(partitions);
                    let answer = MetadataResponse::default()
                        .with_brokers(brokers)
                        .with_topics(vec![topic]);
                    framed(&answer, version, number)
                }
                ApiKey::ListOffsets => {
                    let is_earliest = request
                        .windows(size_of::<i64>())
                        .any(|bytes| bytes == EARLIEST_TIMESTAMP.to_be_bytes());
                    let offset = if is_earliest {
                        0
                    } else {
                        self.messages.len() as i64
                    };
                    let topic = ListOffsetsTopicResponse::default()
                        .with_name(TopicName(text("t")))
                        .with_partitions(vec![
                            ListOffsetsPartitionResponse::default().with_offset(offset),
                        ]);
                    let answer = ListOffsetsResponse::default().with_topics(vec![topic]);
                    framed(&answer, version, number)
                }
                ApiKey::Fetch => {
                    let batch = encode(&self.messages, Compression::None, <[u8]>::to_vec);
                    let topic = FetchableTopicResponse::default()
                        .with_topic(TopicName(text("t")))
                        .with_partitions(vec![PartitionData::default().with_records(Some(batch))]);
                    let answer = FetchResponse::default().with_responses(vec![topic]);
                    framed(&answer, version, number)
                }
                other => panic!("nobody should ask for {other:?}"),
            }
        }
    }

    fn nowhere(host: &str) -> Address {
        Address {
            host: host.to_string(),
            port: 9,
        }
    }

    fn open_security() -> Security {
        Security {
            tls: None,
            credentials: None,
        }
    }

    fn with_password() -> Security {
        Security {
            tls: None,
            credentials: Some(Credentials {
                mechanism: SaslMechanism::Plain,
                username: "reader".to_string(),
                password: "secret".to_string(),
            }),
        }
    }

    #[tokio::test]
    async fn the_only_broker_is_read_wherever_it_says_it_is() {
        let broker = FakeBroker::new(vec![nowhere("broker.invalid")]);
        let asked = broker.asked.clone();
        let cluster = Cluster::new(vec![broker.listen().await], open_security());
        let partitions = cluster.partitions("t").await.expect("the topic is found");
        assert_eq!(partitions, [0]);
        let end = cluster
            .offsets("t", &partitions, Moment::Latest)
            .await
            .expect("the end is found");
        assert_eq!(end, BTreeMap::from([(0, 5)]));
        let fetched = cluster.fetch("t", 0, 2, 1_000).await.expect("it is read");
        assert_eq!(fetched.messages.len(), 5, "a broker sends whole batches");
        assert_eq!(fetched.next_offset, Some(5));
        let asked = asked.lock().expect("not poisoned").clone();
        let introductions = asked
            .iter()
            .filter(|key| **key == ApiKey::ApiVersions as i16)
            .count();
        assert_eq!(introductions, 1, "one connection is used again and again");
    }

    #[tokio::test]
    async fn an_advertised_address_that_cannot_be_reached_is_named() {
        let broker = FakeBroker::new(vec![nowhere("kafka-0.invalid"), nowhere("kafka-1.invalid")]);
        let bootstrap = broker.listen().await;
        let cluster = Cluster::new(vec![bootstrap.clone()], open_security());
        cluster.partitions("t").await.expect("the topic is found");
        let error = cluster
            .fetch("t", 0, 0, 1_000)
            .await
            .expect_err("the leader is out of reach");
        let error = format!("{error:#}");
        for part in [
            "kafka-0.invalid:9",
            "advertised",
            &bootstrap.to_string(),
            "Broker 1",
        ] {
            assert!(error.contains(part), "{error}");
        }
    }

    #[tokio::test]
    async fn the_next_address_is_tried_when_one_does_not_answer() {
        let broker = FakeBroker::new(vec![nowhere("broker.invalid")]);
        let bootstrap = broker.listen().await;
        // A port that was free a moment ago refuses at once.
        let refused = {
            let listener = TcpListener::bind(("127.0.0.1", 0)).await.expect("a port");
            Address {
                host: "127.0.0.1".to_string(),
                port: listener.local_addr().expect("an address").port(),
            }
        };
        let cluster = Cluster::new(vec![refused.clone(), bootstrap], open_security());
        cluster.partitions("t").await.expect("the second answers");
        let nobody = Cluster::new(vec![refused.clone(), refused.clone()], open_security());
        let error = nobody.partitions("t").await.expect_err("nobody is there");
        assert!(format!("{error:#}").contains(&refused.to_string()));
        assert!(crate::is_transport_error(&error));
    }

    #[tokio::test]
    async fn a_password_is_sent_and_a_refusal_is_told() {
        let mut broker = FakeBroker::new(vec![nowhere("broker.invalid")]);
        let cluster = Cluster::new(vec![broker.clone().listen().await], with_password());
        cluster.partitions("t").await.expect("it is let in");
        let asked = broker.asked.lock().expect("not poisoned").clone();
        assert_eq!(
            asked,
            [
                ApiKey::ApiVersions as i16,
                ApiKey::SaslHandshake as i16,
                ApiKey::SaslAuthenticate as i16,
                ApiKey::Metadata as i16
            ]
        );
        broker.takes_password = false;
        let cluster = Cluster::new(vec![broker.listen().await], with_password());
        let error = cluster.partitions("t").await.expect_err("it is refused");
        let error = format!("{error:#}");
        assert!(error.contains("wrong password"), "{error}");
        assert!(!error.contains("secret"), "{error}");
    }

    #[tokio::test]
    async fn a_server_that_is_not_kafka_is_told_apart() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.expect("a port");
        let address = Address {
            host: "127.0.0.1".to_string(),
            port: listener.local_addr().expect("an address").port(),
        };
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut request = [0; 8];
                stream.read_exact(&mut request).await.ok();
                stream
                    .write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n")
                    .await
                    .ok();
            }
        });
        let cluster = Cluster::new(vec![address], open_security());
        let error = cluster.partitions("t").await.expect_err("it is not Kafka");
        let error = format!("{error:#}");
        assert!(error.contains("not a reply of a Kafka broker"), "{error}");
        assert!(error.contains("choose an SSL mode"), "{error}");
    }

    #[test]
    fn no_request_of_the_client_writes() {
        // The keys of everything `questions!` lists outside of the tests.
        let keys = [
            ApiVersionsRequest::KEY,
            SaslHandshakeRequest::KEY,
            SaslAuthenticateRequest::KEY,
            MetadataRequest::KEY,
            ListOffsetsRequest::KEY,
            FetchRequest::KEY,
            DescribeConfigsRequest::KEY,
            ListGroupsRequest::KEY,
            FindCoordinatorRequest::KEY,
            OffsetFetchRequest::KEY,
        ];
        for writes in [
            ApiKey::Produce,
            ApiKey::OffsetCommit,
            ApiKey::JoinGroup,
            ApiKey::CreateTopics,
            ApiKey::DeleteTopics,
            ApiKey::DeleteRecords,
            ApiKey::AlterConfigs,
        ] {
            assert!(!keys.contains(&writes));
        }
    }
}
