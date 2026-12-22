# 🤖 Dashboard de Cuota IA — Unificado

Monitoreo en tiempo real del uso restante de tus planes de IA.

## Proveedores soportados

| Proveedor | Método | ¿Cuota restante? | Estado |
|---|---|---|---|
| **Google Antigravity IDE** | CLI oficial `agy --print "/usage"` | ✅ cuotas semanal/5h por familia | Requiere login OAuth de `agy` |
| **Claude (varias cuentas)** | API de uso con OAuth local de Claude Code | ✅ ventanas 5h/7d por cuenta | ✅ Descubrimiento automático |
| **OpenAI Codex ×2** | API de uso con OAuth local de Codex y Hermes | ✅ `used_percent` ventanas 5h/7d por cuenta | ✅ Descubrimiento automático |
| **Z.AI Coding Plan** | Probe HTTP + detección de 429 | ⚠️ Solo disponible/no disponible + límites teóricos | ✅ Funciona sin configuración |

## Instalación rápida

```bash
# 1. Login OAuth de Antigravity (una sola vez)
agy --print "/usage"
```

## Detalles técnicos

### Antigravity IDE
- **Fuente**: `agy --print "/usage"`, que expone cuotas separadas por familia y ventana
- **Auth**: OAuth 2.0 de Google gestionado por `agy`
- **Datos**: Gemini y Claude/GPT conservan sus ventanas semanal y de 5 horas. Gemini 4 Argon se muestra como grupo separado; si la CLI solo expone su cuota semanal, no se inventa una ventana de 5 horas.
- **Fallback**: `antigravity-usage quota --refresh`; si falla, el último snapshot se marca como desactualizado y no se presenta como cuota actual

### Claude
- **Cuentas**: `~/.claude`, cualquier otro perfil `~/.claude*` con sesión y `CLAUDE_CONFIG_DIR`. Se deduplica por cuenta + organización
- **Presentación**: una tarjeta (nombre, plan, correo y color propio) y una barra de bandeja por cuenta
- **API local**: `claude_accounts` trae todas las cuentas; `claude` conserva la primera (`~/.claude`)
- **Token**: nunca se refresca desde aquí; si vence, abre Claude Code con ese perfil para renovarlo
- **Canje automático de resets**: solo en los perfiles de `AUTO_REDEEM_DIRS` (`claude.rs`): `~/.claude` y `~/.claude_personal`; los demás son de solo lectura. Requiere el widget abierto y el token de esa cuenta vigente a la hora del canje

### OpenAI Codex
- **Fuentes OAuth**: `~/.codex/auth.json`, `%LOCALAPPDATA%/hermes/auth.json` y la interfaz `opencode auth export openai` de OpenCode 2; el antiguo `~/.local/share/opencode/auth.json` queda como respaldo para instalaciones anteriores. Las credenciales se capturan en memoria y no se imprimen ni exportan a archivos.
- **API**: consulta de uso autenticada; los tokens sólo se leen en memoria
- **Multi-cuenta**: deduplica por `chatgpt_account_id`; ante la misma cuenta prefiere el token vigente (si el cacheado de un tool expira, usa el de otro tool que siga vivo)
- **Datos**: `used_percent` por ventana (5h/7d). La API cambió de forma: puede exponer solo la semanal como `primary` con `secondary` en null — las ventanas se etiquetan por su duración real (`window_hours`), no por posición
- **También**: `plan_type` (Plus/Pro) y `credits`

### Z.AI Coding Plan
- **Sin endpoint de billing**: Probados 12+ endpoints → todos 404
- **Estrategia**: Probe HTTP → 200 = disponible, 429 = agotado
- **Cuota real**: Disponible en `z.ai → Usage Statistics` (requiere login web)
- **Límites del plan**:
  - Lite: 80 prompts/5h, 400/semana
  - Pro: 400 prompts/5h, 2000/semana
  - Max: 1600 prompts/5h, 8000/semana

## Cron job de Hermes

Se creó un cron job que reporta el estado cada 2 horas:

```bash
hermes cron list  # ver el job
```

## Archivos

| Archivo | Descripción |
|---|---|
| `dashboard.html` | Dashboard HTML con tarjetas y barras de progreso |
