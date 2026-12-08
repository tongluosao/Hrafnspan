// 中继房间名派生：由中继地址算出两端一致的固定房间，用户不再手填。
// 被控端接入后必须同样调用 deriveRelayRoom()，否则两端房间不一致；鉴权由中继 TLS 与控制端公钥核对兜底。
#pragma once

#include <QCryptographicHash>
#include <QString>

// 归一化：去空白、转小写、去掉末尾斜杠，字符串不同就会算出不同房间。
inline QString deriveRelayRoom(const QString &relayAddr)
{
    QString normalized = relayAddr.trimmed().toLower();
    while (normalized.endsWith(QLatin1Char('/')))
        normalized.chop(1);
    if (normalized.isEmpty())
        return QString();
    const QByteArray digest =
        QCryptographicHash::hash(normalized.toUtf8(), QCryptographicHash::Sha256).toHex().left(20);
    // 前缀 or- 便于在 relays 日志里识别；字符集与 crates/hrafnspan-relay 的 validate_room 一致。
    return QStringLiteral("or-") + QString::fromLatin1(digest);
}
