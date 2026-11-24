# ============================================================
#  Verificador educativo de mouse jiggler para Teams
#  Ejecutar en la sesion interactiva del usuario (NO como servicio).
#  Mide GetLastInputInfo, la misma senal que Teams consulta
#  para ponerte en Ausente tras ~5 minutos sin actividad.
# ============================================================

Add-Type -Namespace W -Name U -MemberDefinition @'
[DllImport("user32.dll")] public static extern bool GetLastInputInfo(ref LASTINPUTINFO plii);
[DllImport("user32.dll")] public static extern void mouse_event(uint dwFlags, int dx, int dy, uint dwData, UIntPtr dwExtraInfo);
[DllImport("user32.dll")] public static extern IntPtr GetProcessWindowStation();
[DllImport("user32.dll", CharSet=CharSet.Auto)] public static extern bool GetUserObjectInformation(IntPtr hObj, int nIndex, System.Text.StringBuilder pvInfo, int nLength, out int lpnLengthNeeded);
public struct LASTINPUTINFO { public uint cbSize; public uint dwTime; }
'@

$MOUSEEVENTF_MOVE = 0x0001
$UMBRAL_AUSENTE  = 300   # segundos: Teams pasa a Ausente cerca de aqui

function Get-IdleSeconds {
    $li = New-Object W.U+LASTINPUTINFO
    $li.cbSize = [System.Runtime.InteropServices.Marshal]::SizeOf($li)
    [void][W.U]::GetLastInputInfo([ref]$li)
    return [math]::Round(([Environment]::TickCount - $li.dwTime) / 1000, 2)
}

function Get-WindowStationName {
    $sb = New-Object System.Text.StringBuilder 256
    $len = 0
    [void][W.U]::GetUserObjectInformation([W.U]::GetProcessWindowStation(), 2, $sb, 256, [ref]$len)
    return $sb.ToString()
}

function Show-Cabecera {
    $ws = Get-WindowStationName
    Write-Host "===================================================" -ForegroundColor Cyan
    Write-Host "  Verificador de mouse jiggler - Teams presence"    -ForegroundColor Cyan
    Write-Host "===================================================" -ForegroundColor Cyan
    Write-Host "  Window Station: $ws" -NoNewline
    if ($ws -eq 'WinSta0') {
        Write-Host "   (sesion interactiva: pruebas validas)" -ForegroundColor Green
    } else {
        Write-Host "   (NO interactiva: las pruebas no valen)" -ForegroundColor Yellow
    }
    Write-Host ""
}

# ============================================================
#  OPCION 1 - Jiggler continuo
# ============================================================
function Start-JigglerContinuo {
    Clear-Host
    Show-Cabecera
    Write-Host "  JIGGLER CONTINUO" -ForegroundColor White
    Write-Host "  Inyecta movimiento cada segundo para mantener el" -ForegroundColor Gray
    Write-Host "  contador de inactividad en cero." -ForegroundColor Gray
    Write-Host ""

    $intervalo = 1000
    $resp = Read-Host "  Intervalo en segundos (Enter = 1)"
    if ($resp -match '^\d+$' -and [int]$resp -gt 0) { $intervalo = [int]$resp * 1000 }

    Write-Host ""
    Write-Host "  Corriendo. Presiona Ctrl+C para detener." -ForegroundColor Yellow
    Write-Host ""

    $dx = 2
    $dy = 2
    $iter = 0
    $inicio = Get-Date

    while ($true) {
        # Movimiento pequeno y alternado: el cursor no se va del sitio
        [W.U]::mouse_event($MOUSEEVENTF_MOVE, $dx, $dy, 0, [UIntPtr]::Zero)
        $dx = -$dx
        $dy = -$dy

        $iter++
        Start-Sleep -Milliseconds $intervalo
        $idle = Get-IdleSeconds
        $transcurrido = [math]::Round(((Get-Date) - $inicio).TotalSeconds, 0)

        $estado = if ($idle -lt ($UMBRAL_AUSENTE - 60)) {
            "ACTIVO"
        } elseif ($idle -lt $UMBRAL_AUSENTE) {
            "EN RIESGO"
        } else {
            "AUSENTE"
        }
        $color = if ($estado -eq "ACTIVO") { "Green" } elseif ($estado -eq "EN RIESGO") { "Yellow" } else { "Red" }

        Write-Host ("  [{0,5}s] pulso #{1,-5} idle={2,6}s  -> {3}" -f $transcurrido, $iter, $idle, $estado) -ForegroundColor $color
    }
}

# ============================================================
#  OPCION 2 - Test de idle
# ============================================================
function Start-TestIdle {
    Clear-Host
    Show-Cabecera
    Write-Host "  TEST DE IDLE" -ForegroundColor White
    Write-Host ""

    # --- Prueba 1 ---
    Write-Host "[1] Inactividad natural. NO toques el raton ni el teclado." -ForegroundColor White
    Write-Host "    Midiendo 5 segundos..."
    $a = Get-IdleSeconds
    Start-Sleep -Seconds 5
    $b = Get-IdleSeconds
    Write-Host ("    Idle inicial: {0}s   final: {1}s   delta: +{2}s" -f $a, $b, [math]::Round($b - $a, 2))
    Write-Host ""

    # --- Prueba 2 ---
    Write-Host "[2] Input inyectado por software (mouse_event)." -ForegroundColor White
    $antes = Get-IdleSeconds
    [W.U]::mouse_event($MOUSEEVENTF_MOVE, 5, 5, 0, [UIntPtr]::Zero)
    Start-Sleep -Milliseconds 500
    $despues = Get-IdleSeconds
    Write-Host ("    Idle antes: {0}s   despues: {1}s" -f $antes, $despues)
    if ($despues -lt 2) {
        Write-Host "    RESULTADO: contador reiniciado. El software SI cuenta." -ForegroundColor Green
    } else {
        Write-Host "    RESULTADO: contador sin reiniciar. El input no llego aqui." -ForegroundColor Yellow
    }
    Write-Host ""

    # --- Prueba 3 ---
    Write-Host "[3] Input fisico (tu mano o un jiggler USB)." -ForegroundColor White
    Write-Host "    Tienes 15 segundos. Mueve el raton a mano una vez,"
    Write-Host "    o deja el jiggler USB actuando."
    Write-Host ""
    $detectado = $false
    $i = 0
    while ($i -lt 15) {
        $idle = Get-IdleSeconds
        $marca = ""
        if ($idle -lt 1.5) {
            $marca = "  <-- INPUT DETECTADO"
            $detectado = $true
        }
        Write-Host ("    t={0,2}s  idle={1,6}s{2}" -f $i, $idle, $marca)
        Start-Sleep -Seconds 1
        $i++
    }
    Write-Host ""
    if ($detectado) {
        Write-Host "    RESULTADO: input fisico confirmado. Teams recibe la senal." -ForegroundColor Green
    } else {
        Write-Host "    RESULTADO: no se detecto input. Repite o revisa la conexion." -ForegroundColor Yellow
    }
    Write-Host ""
    Write-Host "===================================================" -ForegroundColor Cyan
    Write-Host " Como leerlo:" -ForegroundColor Cyan
    Write-Host "  - Teams consulta esta misma fuente y pasa a Ausente"
    Write-Host "    tras ~5 min sin que el contador se reinicie."
    Write-Host "  - Bloquear pantalla o suspender pone Ausente al"
    Write-Host "    instante, sin esperar los 5 minutos."
    Write-Host "===================================================" -ForegroundColor Cyan
}

# ============================================================
#  MENU
# ============================================================
while ($true) {
    Clear-Host
    Show-Cabecera
    Write-Host "  1  Jiggler continuo" -ForegroundColor White
    Write-Host "  2  Test de idle" -ForegroundColor White
    Write-Host "  0  Salir" -ForegroundColor Gray
    Write-Host ""
    $op = Read-Host "  Elige una opcion"

    switch ($op.Trim()) {
        '1' {
            try { Start-JigglerContinuo }
            catch [System.Management.Automation.PipelineStoppedException] { }
        }
        '2' {
            Start-TestIdle
            Write-Host ""
            [void](Read-Host "  Enter para volver al menu")
        }
        '0' { return }
        '' { }
        default {
            Write-Host "  Opcion no valida." -ForegroundColor Yellow
            Start-Sleep -Seconds 1
        }
    }
}
