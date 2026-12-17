// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

#[event("path_secret_map:initialized")]
#[subject(endpoint)]
struct PathSecretMapInitialized {
    /// The capacity of the path secret map
    #[measure("capacity")]
    capacity: usize,
}

#[event("path_secret_map:uninitialized")]
#[subject(endpoint)]
struct PathSecretMapUninitialized {
    /// The capacity of the path secret map
    #[measure("capacity")]
    capacity: usize,

    /// The number of entries in the map
    #[measure("entries")]
    entries: usize,

    #[measure("lifetime", Duration)]
    lifetime: core::time::Duration,
}

/// Why a background re-handshake was requested.
///
/// Note that this deliberately has no user-initiated variant: those handshakes are driven
/// directly and never routed through the path secret map, so they cannot be reported here.
#[derive(Debug, Copy, Clone)]
enum HandshakeReason {
    /// Periodic re-handshaking.
    Periodic,
    /// Driven by remote packets (e.g., unknown path secret or replay detection).
    Remote,
    /// The path secret ran out of key IDs, so it can no longer be used for sending.
    KeyIdExhaustion,
}

#[event("path_secret_map:background_handshake_requested")]
#[subject(endpoint)]
/// Emitted when a background handshake is requested
struct PathSecretMapBackgroundHandshakeRequested<'a> {
    #[nominal_counter("peer_address.protocol")]
    peer_address: SocketAddress<'a>,
    /// Why the handshake was requested
    #[nominal_counter("reason")]
    reason: HandshakeReason,
}

#[event("path_secret_map:entry_inserted")]
#[subject(endpoint)]
/// Emitted when the entry is inserted into the path secret map
struct PathSecretMapEntryInserted<'a> {
    #[nominal_counter("peer_address.protocol")]
    peer_address: SocketAddress<'a>,

    #[snapshot("[HIDDEN]")]
    credential_id: &'a [u8],
}

#[event("path_secret_map:entry_ready")]
#[subject(endpoint)]
/// Emitted when the entry is considered ready for use
struct PathSecretMapEntryReady<'a> {
    #[nominal_counter("peer_address.protocol")]
    peer_address: SocketAddress<'a>,

    #[snapshot("[HIDDEN]")]
    credential_id: &'a [u8],
}

#[event("path_secret_map:entry_replaced")]
#[subject(endpoint)]
/// Emitted when an entry is replaced by a new one for the same `peer_address`
struct PathSecretMapEntryReplaced<'a> {
    #[nominal_counter("peer_address.protocol")]
    peer_address: SocketAddress<'a>,

    #[snapshot("[HIDDEN]")]
    new_credential_id: &'a [u8],

    #[snapshot("[HIDDEN]")]
    previous_credential_id: &'a [u8],

    /// Time since insertion of the replaced entry
    #[measure("replaced_age", Duration)]
    replaced_age: core::time::Duration,
}

#[derive(Debug, Copy, Clone)]
enum EvictionReason {
    /// Capacity of map exceeded.
    Capacity,
    /// UnknownPathSecret received, removing entry.
    UnknownPathSecret,
    /// A newer entry is replacing this one, so we're retiring these.
    Retiring,
    /// The local endpoint that created this entry was dropped.
    LocalEndpointDropped,
}

#[event("path_secret_map:id_entry_evicted")]
#[subject(endpoint)]
/// Emitted when an entry is evicted due to running out of space
struct PathSecretMapIdEntryEvicted<'a> {
    #[nominal_counter("peer_address.protocol")]
    peer_address: SocketAddress<'a>,

    #[snapshot("[HIDDEN]")]
    credential_id: &'a [u8],

    /// Time since insertion of this entry
    #[measure("age", Duration)]
    #[snapshot("[HIDDEN]")]
    age: core::time::Duration,

    #[measure("time_since_last_accessed", Duration)]
    time_since_last_accessed: core::time::Duration,

    #[nominal_counter("reason")]
    reason: EvictionReason,
}

#[event("path_secret_map:addr_entry_evicted")]
#[subject(endpoint)]
/// Emitted when an entry is evicted due to running out of space
struct PathSecretMapAddressEntryEvicted<'a> {
    #[nominal_counter("peer_address.protocol")]
    peer_address: SocketAddress<'a>,

    #[snapshot("[HIDDEN]")]
    credential_id: &'a [u8],

    /// Time since insertion of this entry
    #[measure("age", Duration)]
    age: core::time::Duration,

    #[measure("time_since_last_accessed", Duration)]
    time_since_last_accessed: core::time::Duration,

    #[nominal_counter("reason")]
    reason: EvictionReason,
}

/// Why an UnknownPathSecret packet was sent.
#[derive(Debug, Copy, Clone)]
enum UnknownPathSecretPacketSentReason {
    /// A proactive notification to a peer recovered from disk.
    Proactive,
    /// A reply to a packet whose credential was absent from the path secret map.
    FailedLookup,
}

#[event("path_secret_map:unknown_path_secret_packet_sent")]
#[subject(endpoint)]
/// Emitted when an UnknownPathSecret packet was sent
struct UnknownPathSecretPacketSent<'a> {
    #[nominal_counter("peer_address.protocol")]
    peer_address: SocketAddress<'a>,

    #[snapshot("[HIDDEN]")]
    credential_id: &'a [u8],

    #[nominal_counter("reason")]
    reason: UnknownPathSecretPacketSentReason,
}

#[event("path_secret_map:unknown_path_secret_packet_received")]
#[subject(endpoint)]
/// Emitted when an UnknownPathSecret packet was received
struct UnknownPathSecretPacketReceived<'a> {
    #[nominal_counter("peer_address.protocol")]
    peer_address: SocketAddress<'a>,

    #[snapshot("[HIDDEN]")]
    credential_id: &'a [u8],
}

#[event("path_secret_map:unknown_path_secret_packet_accepted")]
#[subject(endpoint)]
/// Emitted when an UnknownPathSecret packet was authentic and processed
struct UnknownPathSecretPacketAccepted<'a> {
    #[nominal_counter("peer_address.protocol")]
    peer_address: SocketAddress<'a>,

    #[snapshot("[HIDDEN]")]
    credential_id: &'a [u8],

    /// The age of the entry the peer indicated it doesn't know about.
    #[measure("age", Duration)]
    #[snapshot("[HIDDEN]")]
    age: core::time::Duration,

    #[bool_counter("evicted")]
    evicted: bool,

    #[bool_counter("scheduled_handshake")]
    scheduled_handshake: bool,
}

#[event("path_secret_map:unknown_path_secret_packet_rejected")]
#[subject(endpoint)]
/// Emitted when an UnknownPathSecret packet was rejected as invalid
struct UnknownPathSecretPacketRejected<'a> {
    #[nominal_counter("peer_address.protocol")]
    peer_address: SocketAddress<'a>,

    #[snapshot("[HIDDEN]")]
    credential_id: &'a [u8],
}

#[event("path_secret_map:unknown_path_secret_packet_dropped")]
#[subject(endpoint)]
/// Emitted when an UnknownPathSecret packet was dropped due to a missing entry
struct UnknownPathSecretPacketDropped<'a> {
    #[nominal_counter("peer_address.protocol")]
    peer_address: SocketAddress<'a>,

    #[snapshot("[HIDDEN]")]
    credential_id: &'a [u8],
}

#[event("path_secret_map:key_accepted")]
#[subject(endpoint)]
/// Emitted when a credential is accepted (i.e., post packet authentication and passes replay
/// check).
struct KeyAccepted<'a> {
    #[snapshot("[HIDDEN]")]
    credential_id: &'a [u8],

    key_id: u64,

    /// How far away this credential is from the leading edge of key IDs (after updating the edge).
    ///
    /// Zero if this shifted us forward.
    #[measure("gap")]
    gap: u64,

    /// How far away this credential is from the leading edge of key IDs (before updating the edge).
    ///
    /// Zero if this didn't change the leading edge.
    #[measure("forward_shift")]
    forward_shift: u64,
}

#[event("path_secret_map:replay_definitely_detected")]
#[subject(endpoint)]
/// Emitted when credential replay was definitely detected
struct ReplayDefinitelyDetected<'a> {
    #[snapshot("[HIDDEN]")]
    credential_id: &'a [u8],

    key_id: u64,
}

#[event("path_secret_map:replay_potentially_detected")]
#[subject(endpoint)]
/// Emitted when credential replay was potentially detected, but could not be verified
/// due to a limiting tracking window
struct ReplayPotentiallyDetected<'a> {
    #[snapshot("[HIDDEN]")]
    credential_id: &'a [u8],

    key_id: u64,

    #[measure("gap")]
    gap: u64,
}

#[event("path_secret_map:replay_detected_packet_sent")]
#[subject(endpoint)]
/// Emitted when an ReplayDetected packet was sent
struct ReplayDetectedPacketSent<'a> {
    #[nominal_counter("peer_address.protocol")]
    peer_address: SocketAddress<'a>,

    #[snapshot("[HIDDEN]")]
    credential_id: &'a [u8],
}

#[event("path_secret_map:replay_detected_packet_received")]
#[subject(endpoint)]
/// Emitted when an ReplayDetected packet was received
struct ReplayDetectedPacketReceived<'a> {
    #[nominal_counter("peer_address.protocol")]
    peer_address: SocketAddress<'a>,

    #[snapshot("[HIDDEN]")]
    credential_id: &'a [u8],
}

#[event("path_secret_map:replay_detected_packet_accepted")]
#[subject(endpoint)]
/// Emitted when an StaleKey packet was authentic and processed
struct ReplayDetectedPacketAccepted<'a> {
    #[nominal_counter("peer_address.protocol")]
    peer_address: SocketAddress<'a>,

    #[snapshot("[HIDDEN]")]
    credential_id: &'a [u8],

    key_id: u64,
}

#[event("path_secret_map:replay_detected_packet_rejected")]
#[subject(endpoint)]
/// Emitted when an ReplayDetected packet was rejected as invalid
struct ReplayDetectedPacketRejected<'a> {
    #[nominal_counter("peer_address.protocol")]
    peer_address: SocketAddress<'a>,

    #[snapshot("[HIDDEN]")]
    credential_id: &'a [u8],
}

#[event("path_secret_map:replay_detected_packet_dropped")]
#[subject(endpoint)]
/// Emitted when an ReplayDetected packet was dropped due to a missing entry
struct ReplayDetectedPacketDropped<'a> {
    #[nominal_counter("peer_address.protocol")]
    peer_address: SocketAddress<'a>,

    #[snapshot("[HIDDEN]")]
    credential_id: &'a [u8],
}

#[event("path_secret_map:stale_key_packet_sent")]
#[subject(endpoint)]
/// Emitted when an StaleKey packet was sent
struct StaleKeyPacketSent<'a> {
    #[nominal_counter("peer_address.protocol")]
    peer_address: SocketAddress<'a>,

    #[snapshot("[HIDDEN]")]
    credential_id: &'a [u8],
}

#[event("path_secret_map:stale_key_packet_received")]
#[subject(endpoint)]
/// Emitted when an StaleKey packet was received
struct StaleKeyPacketReceived<'a> {
    #[nominal_counter("peer_address.protocol")]
    peer_address: SocketAddress<'a>,

    #[snapshot("[HIDDEN]")]
    credential_id: &'a [u8],
}

#[event("path_secret_map:stale_key_packet_accepted")]
#[subject(endpoint)]
/// Emitted when an StaleKey packet was authentic and processed
struct StaleKeyPacketAccepted<'a> {
    #[nominal_counter("peer_address.protocol")]
    peer_address: SocketAddress<'a>,

    #[snapshot("[HIDDEN]")]
    credential_id: &'a [u8],
}

#[event("path_secret_map:stale_key_packet_rejected")]
#[subject(endpoint)]
/// Emitted when an StaleKey packet was rejected as invalid
struct StaleKeyPacketRejected<'a> {
    #[nominal_counter("peer_address.protocol")]
    peer_address: SocketAddress<'a>,

    #[snapshot("[HIDDEN]")]
    credential_id: &'a [u8],
}

#[event("path_secret_map:stale_key_packet_dropped")]
#[subject(endpoint)]
/// Emitted when an StaleKey packet was dropped due to a missing entry
struct StaleKeyPacketDropped<'a> {
    #[nominal_counter("peer_address.protocol")]
    peer_address: SocketAddress<'a>,

    #[snapshot("[HIDDEN]")]
    credential_id: &'a [u8],
}

#[event("path_secret_map:address_cache_accessed")]
#[subject(endpoint)]
/// Emitted when the cache is accessed by peer address
///
/// This can be used to track cache hit ratios
struct PathSecretMapAddressCacheAccessed<'a> {
    #[nominal_counter("peer_address.protocol")]
    peer_address: SocketAddress<'a>,

    #[bool_counter("hit")]
    hit: bool,
}

#[event("path_secret_map:address_cache_accessed_entry")]
#[subject(endpoint)]
/// Emitted when the cache is accessed by peer address successfully
///
/// Provides more information about the accessed entry.
struct PathSecretMapAddressCacheAccessedHit<'a> {
    #[nominal_counter("peer_address.protocol")]
    peer_address: SocketAddress<'a>,

    #[measure("age", Duration)]
    age: core::time::Duration,
}

#[event("path_secret_map:id_cache_accessed")]
#[subject(endpoint)]
/// Emitted when the cache is accessed by path secret ID
///
/// This can be used to track cache hit ratios
struct PathSecretMapIdCacheAccessed<'a> {
    #[snapshot("[HIDDEN]")]
    credential_id: &'a [u8],

    #[bool_counter("hit")]
    hit: bool,
}

#[event("path_secret_map:id_cache_accessed_entry")]
#[subject(endpoint)]
/// Emitted when the cache is accessed by path secret ID successfully
///
/// Provides more information about the accessed entry.
struct PathSecretMapIdCacheAccessedHit<'a> {
    #[snapshot("[HIDDEN]")]
    credential_id: &'a [u8],

    #[measure("age", Duration)]
    age: core::time::Duration,
}

#[event("path_secret_map:cleaner_cycled")]
#[subject(endpoint)]
/// Emitted when the cleaner task performed a single cycle
///
/// This can be used to track cache utilization
struct PathSecretMapCleanerCycled {
    /// The number of Path Secret ID entries left after the cleaning cycle
    #[measure("entries.id")]
    id_entries: usize,

    /// The number of Path Secret ID entries that were retired in the cycle
    #[measure("entries.id.retired")]
    id_entries_retired: usize,

    /// Count of entries accessed since the last cycle
    #[measure("entries.id.active")]
    id_entries_active: usize,

    /// The utilization percentage of the active number of entries after the cycle
    #[measure("entries.id.active.utilization", Percent)]
    id_entries_active_utilization: f32,

    /// The utilization percentage of the available number of entries after the cycle
    #[measure("entries.id.utilization", Percent)]
    id_entries_utilization: f32,

    /// The utilization percentage of the available number of entries before the cycle
    #[measure("entries.id.utilization.initial", Percent)]
    id_entries_initial_utilization: f32,

    /// The number of SocketAddress entries left after the cleaning cycle
    #[measure("entries.address")]
    address_entries: usize,

    /// Count of entries accessed since the last cycle
    #[measure("entries.address.active")]
    address_entries_active: usize,

    /// The utilization percentage of the active number of entries after the cycle
    #[measure("entries.address.active.utilization", Percent)]
    address_entries_active_utilization: f32,

    /// The number of SocketAddress entries that were retired in the cycle
    #[measure("entries.address.retired")]
    address_entries_retired: usize,

    /// The utilization percentage of the available number of address entries after the cycle
    #[measure("entries.address.utilization", Percent)]
    address_entries_utilization: f32,

    /// The utilization percentage of the available number of address entries before the cycle
    #[measure("entries.address.utilization.initial", Percent)]
    address_entries_initial_utilization: f32,

    /// The number of Path Secret ID entries created within the last rehandshake period (usually 24
    /// hours)
    #[measure("entries.id.in_last_hs_period")]
    id_entries_in_last_hs_period: usize,

    /// The number of Path Secret ID entries created as a client within the last rehandshake period
    #[measure("entries.id.in_last_hs_period.client")]
    id_entries_in_last_hs_period_client: usize,

    /// The percentage of cache capacity occupied by recent client Path Secret ID entries
    #[measure("entries.id.in_last_hs_period.client.utilization", Percent)]
    id_entries_in_last_hs_period_client_utilization: f32,

    /// The number of Path Secret ID entries created as a server within the last rehandshake period
    #[measure("entries.id.in_last_hs_period.server")]
    id_entries_in_last_hs_period_server: usize,

    /// The percentage of cache capacity occupied by recent server Path Secret ID entries
    #[measure("entries.id.in_last_hs_period.server.utilization", Percent)]
    id_entries_in_last_hs_period_server_utilization: f32,

    /// The utilization percentage of Path Secret ID entries created within the last rehandshake
    /// period (usually 24 hours)
    #[measure("entries.id.in_last_hs_period.utilization", Percent)]
    id_entries_in_last_hs_period_utilization: f32,

    /// The number of handshake requests that are pending after the cleaning cycle
    #[measure("handshake_requests")]
    handshake_requests: usize,

    /// The number of handshake requests that were skipped in the cycle due to running out of time
    /// (other background handshakes took too long to complete, and so were postponed to the next
    /// cleaner cycle).
    #[measure("handshake_requests.skipped")]
    handshake_requests_skipped: usize,

    /// How long we kept the handshake lock held (this blocks completing handshakes).
    #[measure("handshake_lock_duration", Duration)]
    handshake_lock_duration: core::time::Duration,

    /// Entries inserted since the previous cycle, or zero unless this cycle journaled
    #[counter("entries.inserted")]
    entries_inserted: u64,

    /// Entries handed to the entry consumer, or zero unless this cycle journaled
    #[counter("entries.journaled")]
    entries_journaled: u64,

    /// Total duration of a cycle.
    #[measure("total_duration", Duration)]
    duration: core::time::Duration,
}

#[event("path_secret_map:serialized")]
#[subject(endpoint)]
/// Emitted when the path secret map is serialized to disk
struct PathSecretMapSerialized {
    /// The number of entries written to the serialized file
    #[measure("entries")]
    entries: usize,

    /// The size of the serialized file, in bytes
    #[measure("file_size", Bytes)]
    file_size: usize,

    /// How long serialization took
    #[measure("duration", Duration)]
    duration: core::time::Duration,

    /// Whether serialization failed
    #[bool_counter("error")]
    error: bool,
}

#[event("path_secret_map:id_cache_write_lock")]
#[subject(endpoint)]
struct PathSecretMapIdWriteLock {
    #[measure("acquire", Duration)]
    acquire: core::time::Duration,
    #[measure("duration", Duration)]
    duration: core::time::Duration,
}

#[event("path_secret_map:address_cache_write_lock")]
#[subject(endpoint)]
struct PathSecretMapAddressWriteLock {
    #[measure("acquire", Duration)]
    acquire: core::time::Duration,
    #[measure("duration", Duration)]
    duration: core::time::Duration,
}

#[event("path_secret_map:datagram_encrypt")]
#[subject(endpoint)]
/// Emitted when a dcQUIC datagram is encrypted
struct PathSecretMapDatagramEncrypt {
    /// The wire size of the encrypted datagram packet
    #[measure("packet_len", Bytes)]
    #[counter("packet_len.total", Bytes)]
    packet_len: usize,
}

#[event("path_secret_map:datagram_decrypt")]
#[subject(endpoint)]
/// Emitted when a dcQUIC datagram is decrypted
struct PathSecretMapDatagramDecrypt {
    /// The wire size of the encrypted datagram packet
    #[measure("packet_len", Bytes)]
    #[counter("packet_len.total", Bytes)]
    packet_len: usize,
}
