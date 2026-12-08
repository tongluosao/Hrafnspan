package com.hrafnspan.mobile

import java.net.InetAddress
import java.net.InetSocketAddress
import java.net.InterfaceAddress
import java.net.NetworkInterface
import java.net.Socket
import java.net.URI
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.channels.Channel
import kotlinx.coroutines.coroutineScope
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch

private data class DirectCandidate(
    val address: String,
    val endpoint: InetSocketAddress,
    val onLink: Boolean,
)

private fun InterfaceAddress.includes(ip: InetAddress): Boolean {
    val local = address.address
    val peer = ip.address
    val prefix = networkPrefixLength.toInt()
    if (local.size != peer.size || prefix !in 1..local.size * 8) return false
    val fullBytes = prefix / 8
    for (index in 0 until fullBytes) {
        if (local[index] != peer[index]) return false
    }
    val remaining = prefix % 8
    if (remaining == 0) return true
    val mask = 0xff shl (8 - remaining)
    return ((local[fullBytes].toInt() xor peer[fullBytes].toInt()) and mask) == 0
}

/** Prefer reachable on-link TCP candidates while giving other routes a short head start budget. */
internal suspend fun probeAccountDirect(addresses: List<String>): String? = coroutineScope {
    val interfaces = runCatching {
        NetworkInterface.getNetworkInterfaces().toList()
            .filter { it.isUp && !it.isLoopback }
            .flatMap { it.interfaceAddresses }
    }.getOrDefault(emptyList())
    val candidates = addresses.mapNotNull { address ->
        val normalized = if (address.startsWith("tcp://", ignoreCase = true)) address.drop(6) else address
        val endpoint = runCatching { URI("tcp://" + normalized) }.getOrNull() ?: return@mapNotNull null
        val host = endpoint.host?.removeSurrounding("[", "]") ?: return@mapNotNull null
        if (endpoint.port !in 1..65535 || endpoint.rawUserInfo != null ||
            !endpoint.rawPath.isNullOrEmpty() || endpoint.rawQuery != null || endpoint.rawFragment != null ||
            !host.matches(Regex("[0-9.]+|[0-9a-fA-F:]+"))
        ) return@mapNotNull null
        val ip = runCatching { InetAddress.getByName(host) }.getOrNull() ?: return@mapNotNull null
        if (ip.isLoopbackAddress || ip.isAnyLocalAddress || ip.isMulticastAddress) return@mapNotNull null
        DirectCandidate(normalized, InetSocketAddress(ip, endpoint.port), interfaces.any { it.includes(ip) })
    }.sortedByDescending { it.onLink }.take(12)
    if (candidates.isEmpty()) return@coroutineScope null

    val results = Channel<String?>(candidates.size)
    val sockets = candidates.map { Socket() }
    val preferOnLink = candidates.first().onLink
    val probes = candidates.zip(sockets).map { (candidate, socket) ->
        launch(Dispatchers.IO) {
            if (preferOnLink && !candidate.onLink) delay(65)
            val reachable = runCatching { socket.connect(candidate.endpoint, 400) }.isSuccess
            runCatching { socket.close() }
            results.trySend(candidate.address.takeIf { reachable })
        }
    }
    try {
        repeat(candidates.size) {
            results.receive()?.let { return@coroutineScope it }
        }
        null
    } finally {
        sockets.forEach { runCatching { it.close() } }
        probes.forEach { it.cancel() }
        results.cancel()
    }
}
