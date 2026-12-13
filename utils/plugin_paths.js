import path from 'node:path'
import { fileURLToPath } from 'node:url'

const __filename = fileURLToPath(import.meta.url)
const __dirname = path.dirname(__filename)

export const PLUGIN_ROOT = path.resolve(__dirname, '..')
export const PLUGIN_DIR_NAME = path.basename(PLUGIN_ROOT)
export const PLUGIN_RELATIVE_PATH = path.basename(path.dirname(PLUGIN_ROOT)) === 'plugins'
    ? path.posix.join('plugins', PLUGIN_DIR_NAME)
    : PLUGIN_ROOT

export const PLUGIN_APPS_DIR = path.join(PLUGIN_ROOT, 'apps')
export const PLUGIN_CONFIG_TEMPLATE_DIR = path.join(PLUGIN_ROOT, 'config_template')
export const PLUGIN_DATA_DIR = path.join(PLUGIN_ROOT, 'data')
export const PLUGIN_DATABASE_DIR = path.join(PLUGIN_DATA_DIR, 'database')
export const PLUGIN_CHARACTERS_DIR = path.join(PLUGIN_DATA_DIR, 'characters')
export const PLUGIN_MOBILE_CLIENT_DIR = path.join(PLUGIN_DATA_DIR, 'mobile_client')
export const PLUGIN_MOBILE_ACCOUNT_DB_FILE = path.join(PLUGIN_DATA_DIR, 'mobile_client_db', 'account.db')
export const PLUGIN_CHROMA_DIR = path.join(PLUGIN_DATA_DIR, 'chroma_db')
export const PLUGIN_LOGS_DIR = path.join(PLUGIN_ROOT, 'logs')
export const PLUGIN_SCRIPTS_DIR = path.join(PLUGIN_ROOT, 'scripts')

export function getPluginConfigDir() {
    const override = String(process.env.AN0_CONFIG_DIR || '').trim()
    return override ? path.resolve(override) : path.join(PLUGIN_ROOT, 'config')
}

export const PLUGIN_CONFIG_DIR = getPluginConfigDir()

export function resolvePluginPath(...segments) {
    return path.join(PLUGIN_ROOT, ...segments)
}
