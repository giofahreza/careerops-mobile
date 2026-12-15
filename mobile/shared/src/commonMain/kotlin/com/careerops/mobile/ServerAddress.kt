package com.careerops.mobile

internal data class ServerAddress(
    val baseUrl: String,
    val origin: String,
)

internal fun parseServerAddress(input: String): ServerAddress? {
    val origin = parseHttpsOrigin(input, allowPath = false) ?: return null
    return ServerAddress(baseUrl = origin, origin = origin)
}

internal fun hasSameHttpsOrigin(baseUrl: String, candidate: String): Boolean {
    val baseOrigin = parseHttpsOrigin(baseUrl, allowPath = false) ?: return false
    return baseOrigin == parseHttpsOrigin(candidate, allowPath = true)
}

private fun parseHttpsOrigin(value: String, allowPath: Boolean): String? {
    val input = value.trim()
    if (!input.startsWith("https://", ignoreCase = true)) return null
    if (input.any(Char::isWhitespace) || input.contains('@') || input.contains('\\')) return null

    val remainder = input.substringAfter("://")
    val authority = if (allowPath) {
        remainder.substringBefore('/').substringBefore('?').substringBefore('#')
    } else {
        remainder.removeSuffix("/")
    }
    if (authority.isEmpty() || authority.contains('/') || authority.contains('?') || authority.contains('#')) return null
    if (authority.startsWith("[") || authority.count { it == ':' } > 1) return null

    val host = authority.substringBefore(':')
    val portText = authority.substringAfter(':', missingDelimiterValue = "")
    if (host.isEmpty() || host.startsWith('.') || host.endsWith('.') || ".." in host) return null
    if (!host.split('.').all { label ->
            label.isNotEmpty() && isAsciiLetterOrDigit(label.first()) && isAsciiLetterOrDigit(label.last()) &&
                label.all { isAsciiLetterOrDigit(it) || it == '-' }
        }
    ) return null

    val port = if (authority.contains(':')) {
        if (portText.isEmpty() || portText.any { it !in '0'..'9' }) return null
        portText.toIntOrNull()?.takeIf { it in 1..65535 } ?: return null
    } else {
        443
    }
    val normalizedPort = if (port == 443) "" else ":$port"
    return "https://${host.lowercase()}$normalizedPort"
}

private fun isAsciiLetterOrDigit(character: Char): Boolean =
    character in 'a'..'z' || character in 'A'..'Z' || character in '0'..'9'
