# Hrafnspan 直连端口的 Windows 防火墙放行（-Check / -Apply / -Remove，默认 -Check）。
# 前提：per-user 安装不会自动建规则；-Apply/-Remove 需管理员，双横线开关靠手工解析 $args。
# 产出：退出码 0 = 已放行或操作成功，1 = 缺规则或失败，2 = 需要管理员权限。

$ErrorActionPreference = 'Stop'
$RulePrefix = 'Hrafnspan Host'
$DefaultPort = 9500

$Action = 'check'
$Port = 0
$ExePath = ''

function Write-Step([string]$Message) {
    Write-Host "[hrafnspan] $Message"
}

function Write-Fail([string]$Message) {
    Write-Host "[hrafnspan] 失败：$Message" -ForegroundColor Red
}

function Exit-With([int]$Code, [string]$Message) {
    if ($Message) { Write-Fail $Message }
    exit $Code
}

function Test-IsAdmin {
    # 验证脚本用它在管理员终端里模拟普通用户，让降级路径可自动化。
    if ($env:HRAFNSPAN_FIREWALL_FORCE_NONADMIN -eq '1') { return $false }
    try {
        $identity = [Security.Principal.WindowsIdentity]::GetCurrent()
        $principal = New-Object Security.Principal.WindowsPrincipal($identity)
        return $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
    } catch {
        return $false
    }
}

function Get-RuleName([string]$ProtoLabel, [string]$ExeName, [int]$Port) {
    return "$RulePrefix ($ProtoLabel) - $ExeName - $Port"
}

function Find-Rule([string]$Name) {
    # DisplayName 与 netsh name= 用同一字符串，两处对「规则在不在」的判断才一致。
    return Get-NetFirewallRule -DisplayName $Name -ErrorAction SilentlyContinue | Select-Object -First 1
}

function Resolve-AgentExe {
    $scriptDir = Split-Path -Parent $PSCommandPath
    $candidates = @(
        (Join-Path $scriptDir 'hrafnspan-agent.exe'),
        (Join-Path (Split-Path -Parent $scriptDir) 'hrafnspan-agent.exe')
    )
    if ($env:LOCALAPPDATA) {
        $candidates += (Join-Path $env:LOCALAPPDATA 'Programs\Hrafnspan\hrafnspan-agent.exe')
    }
    foreach ($candidate in $candidates) {
        if (Test-Path -LiteralPath $candidate -PathType Leaf) { return (Resolve-Path -LiteralPath $candidate).Path }
    }
    return ''
}

for ($i = 0; $i -lt $args.Count; $i++) {
    $raw = [string]$args[$i]
    if ($raw -match '^--?port=(.+)$') { $Port = [int]$Matches[1]; continue }
    if ($raw -match '^--?exe=(.+)$') { $ExePath = $Matches[1]; continue }
    $token = $raw.TrimStart('-').ToLowerInvariant()
    switch ($token) {
        'check' { $Action = 'check' }
        'apply' { $Action = 'apply' }
        'remove' { $Action = 'remove' }
        'port' {
            $i++
            if ($i -ge $args.Count) { Exit-With 1 '-Port 需要一个端口号' }
            $Port = [int]$args[$i]
        }
        'exe' {
            $i++
            if ($i -ge $args.Count) { Exit-With 1 '-Exe 需要一个 agent.exe 的路径' }
            $ExePath = [string]$args[$i]
        }
        default { Exit-With 1 "未知参数：$raw（可用：-Check / -Apply / -Remove / -Port <n> / -Exe <path>）" }
    }
}

if ($Port -le 0) { $Port = $DefaultPort }
if ($Port -lt 1 -or $Port -gt 65535) { Exit-With 1 "端口 $Port 不在 1..65535 之间" }

if (-not $ExePath) { $ExePath = Resolve-AgentExe }
if (-not $ExePath) { Exit-With 1 '找不到 hrafnspan-agent.exe，请用 -Exe 指定路径' }
if (-not (Test-Path -LiteralPath $ExePath -PathType Leaf)) { Exit-With 1 "指定的程序不存在：$ExePath" }
$ExePath = (Resolve-Path -LiteralPath $ExePath).Path
$ExeName = Split-Path -Leaf $ExePath

$isAdmin = Test-IsAdmin
$ruleNames = @(
    (Get-RuleName 'TCP' $ExeName $Port),
    (Get-RuleName 'UDP' $ExeName $Port)
)

Write-Step "程序：$ExePath"
Write-Step "端口：$Port（TCP + UDP 入站）"
Write-Step "动作：$Action；管理员：$isAdmin"

function Get-AdminHint([string]$Verb) {
    return '  powershell -NoProfile -ExecutionPolicy Bypass -File "' + $PSCommandPath + '" -' + $Verb + ' -Port ' + $Port + ' -Exe "' + $ExePath + '"'
}

if ($Action -in @('apply', 'remove') -and -not $isAdmin) {
    $verb = if ($Action -eq 'apply') { 'Apply' } else { 'Remove' }
    Write-Host '[hrafnspan] 当前不是管理员：修改防火墙规则需要提权。' -ForegroundColor Yellow
    Write-Host '[hrafnspan] 请以管理员身份重试，或在被控面板/设置里点「放行防火墙」：' -ForegroundColor Yellow
    Write-Host (Get-AdminHint $verb) -ForegroundColor Yellow
    exit 2
}

try {
    if ($Action -eq 'check') {
        $missing = @()
        foreach ($name in $ruleNames) {
            $rule = Find-Rule $name
            if ($rule -and $rule.Enabled -eq 'True') {
                Write-Step "$name：已放行"
            } elseif ($rule) {
                Write-Step "$name：存在但被禁用（重新启用：-Apply）"
                $missing += $name
            } else {
                Write-Step "$name：缺失"
                $missing += $name
            }
        }

        # 针对本程序的入向 Block 规则优先级高于 Allow，冲突规则要一并列出。
        $blocks = @()
        try {
            $blocks = @(Get-NetFirewallApplicationFilter -Program $ExePath -ErrorAction SilentlyContinue |
                Get-NetFirewallRule -ErrorAction SilentlyContinue |
                Where-Object { $_.Direction -eq 'Inbound' -and $_.Action -eq 'Block' })
        } catch {
            $blocks = @()
        }
        if ($blocks.Count -gt 0) {
            Write-Host "[hrafnspan] 警告：还有 $($blocks.Count) 条针对本程序的入向 Block 规则，Block 优先于 Allow：" -ForegroundColor Yellow
            foreach ($block in $blocks) { Write-Host "  - $($block.DisplayName)" -ForegroundColor Yellow }
        }

        if ($missing.Count -eq 0) {
            Write-Step 'firewall-check: ok'
            exit 0
        }
        Write-Step "firewall-check: missing（$($missing.Count)/$($ruleNames.Count) 条未放行）"
        Write-Host '[hrafnspan] 管理员执行（一次即可，之后不再提示）：' -ForegroundColor Yellow
        Write-Host (Get-AdminHint 'Apply') -ForegroundColor Yellow
        exit 1
    }

    if ($Action -eq 'apply') {
        $added = 0
        foreach ($proto in @('TCP', 'UDP')) {
            $name = Get-RuleName $proto $ExeName $Port
            $rule = Find-Rule $name
            if ($rule) {
                if ($rule.Enabled -ne 'True') {
                    Set-NetFirewallRule -DisplayName $name -Enabled True -ErrorAction Stop
                    Write-Step "$name：已存在但被禁用，已重新启用"
                } else {
                    Write-Step "$name：已存在，跳过"
                }
                continue
            }
            New-NetFirewallRule -DisplayName $name -Description "Hrafnspan 直连端口 $Port" -Direction Inbound -Action Allow -Program $ExePath -Protocol $proto -LocalPort $Port -Profile Any -Enabled True -ErrorAction Stop | Out-Null
            Write-Step "$name：已添加"
            $added++
        }
        Write-Step "firewall-apply: ok（新增 $added 条）"
        exit 0
    }

    if ($Action -eq 'remove') {
        $removed = 0
        foreach ($name in $ruleNames) {
            $rule = Find-Rule $name
            if (-not $rule) { Write-Step "$name：不存在，跳过"; continue }
            Remove-NetFirewallRule -DisplayName $name -ErrorAction Stop
            Write-Step "$name：已删除"
            $removed++
        }
        Write-Step "firewall-remove: ok（删除 $removed 条）"
        exit 0
    }

    Exit-With 1 "未知动作：$Action"
} catch {
    $message = $_.Exception.Message
    if ($message -match 'Access is denied|拒绝访问|权限') {
        Write-Fail "权限不足：$message（请以管理员身份重试）"
        exit 2
    }
    Write-Fail $message
    exit 1
}
