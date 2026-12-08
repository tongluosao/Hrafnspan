// 找不到控制端时给用户的一句话，会话页与账号页共用。
// 单独放一处，避免两个入口出现两种「下一步」。
#pragma once

#include <QString>

// 面向用户的一句话（含下一步）；调用方直接展示，不要再翻译一次。
QString viewerMissingMessage();
