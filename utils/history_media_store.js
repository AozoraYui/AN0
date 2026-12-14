import { createHash, randomUUID } from 'node:crypto'
import fs from 'node:fs'
import path from 'node:path'
import { PLUGIN_MOBILE_CLIENT_DIR } from './plugin_paths.js'
import { getImageMimeType } from './common.js'
import { getMobileAccountStore, MOBILE_ACCOUNT_DB_FILE } from './mobile_account_store.js'

export const HISTORY_IMAGE_MIME_TO_EXT = Object.freeze({
    'image/jpeg': 'jpg',
    'image/png': 'png',
    'image/webp': 'webp',
    'image/gif': 'gif'
})

export const HISTORY_IMAGE_EXT_TO_MIME = Object.freeze({
    jpg: 'image/jpeg',
    png: 'image/png',
    webp: 'image/webp',
    gif: 'image/gif'
})

export const HISTORY_MEDIA_ID_PATTERN = /^[0-9a-f]{8}-[0-9a-f]{4}-[1-8][0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/i

export const DEFAULT_HISTORY_PICTURES_DIR = path.join(PLUGIN_MOBILE_CLIENT_DIR, 'pictures')
export const DEFAULT_HISTORY_AI_PICTURES_DIR = path.join(PLUGIN_MOBILE_CLIENT_DIR, 'ai_pictures')
const DEFAULT_MAX_READ_BYTES = 100 * 1024 * 1024

export function ownerPictureDir(owner, category = 'user', {
    picturesDir = DEFAULT_HISTORY_PICTURES_DIR,
    aiPicturesDir = DEFAULT_HISTORY_AI_PICTURES_DIR
} = {}) {
    const ownerHash = createHash('sha256').update(String(owner)).digest('hex').slice(0, 32)
    const baseDir = category === 'assistant' ? aiPicturesDir : picturesDir
    return path.join(baseDir, ownerHash)
}

export async function savePictureForOwner(owner, buffer, mimeType = '', caption = '', category = 'user', dirs = {}) {
    if (!owner || !Buffer.isBuffer(buffer) || buffer.length === 0) return null
    const detectedMime = getImageMimeType(buffer) || ''
    const requestedMime = String(mimeType || '').trim().toLowerCase()
    const normalizedMime = Object.hasOwn(HISTORY_IMAGE_MIME_TO_EXT, detectedMime)
        ? detectedMime
        : (Object.hasOwn(HISTORY_IMAGE_MIME_TO_EXT, requestedMime) ? requestedMime : '')
    const ext = HISTORY_IMAGE_MIME_TO_EXT[normalizedMime]
    if (!ext) return null
    const id = randomUUID()
    const ownerDir = ownerPictureDir(owner, category, dirs)
    await fs.promises.mkdir(ownerDir, { recursive: true, mode: 0o700 })
    const targetPath = path.join(ownerDir, `${id}.${ext}`)
    const tempPath = path.join(ownerDir, `.${id}.${process.pid}.${randomUUID()}.tmp`)
    try {
        await fs.promises.writeFile(tempPath, buffer, { mode: 0o600 })
        await fs.promises.rename(tempPath, targetPath)
    } catch (error) {
        await fs.promises.unlink(tempPath).catch(() => {})
        throw error
    }
    const safeCaption = typeof caption === 'string' ? caption.trim().slice(0, 240) : ''
    return {
        id,
        mime_type: normalizedMime,
        size_bytes: buffer.length,
        ...(safeCaption ? { caption: safeCaption } : {})
    }
}

export async function readPictureForOwner(owner, mediaId, {
    picturesDir = DEFAULT_HISTORY_PICTURES_DIR,
    aiPicturesDir = DEFAULT_HISTORY_AI_PICTURES_DIR,
    maxBytes = DEFAULT_MAX_READ_BYTES
} = {}) {
    const cleanId = String(mediaId || '').trim().toLowerCase()
    if (!HISTORY_MEDIA_ID_PATTERN.test(cleanId)) return { error: 'invalid_media_id' }
    const dirs = { picturesDir, aiPicturesDir }
    const searchDirs = [
        ownerPictureDir(owner, 'assistant', dirs),
        ownerPictureDir(owner, 'user', dirs)
    ]
    for (const ownerDir of searchDirs) {
        for (const ext of ['jpg', 'png', 'webp', 'gif']) {
            const candidate = path.join(ownerDir, `${cleanId}.${ext}`)
            let stat
            try {
                stat = await fs.promises.lstat(candidate)
            } catch (error) {
                if (error?.code === 'ENOENT') continue
                throw error
            }
            if (!stat.isFile() || stat.isSymbolicLink()) return { error: 'media_not_found' }
            if (stat.size <= 0 || stat.size > maxBytes) return { error: 'media_too_large' }
            const buffer = await fs.promises.readFile(candidate)
            const detected = getImageMimeType(buffer) || HISTORY_IMAGE_EXT_TO_MIME[ext]
            if (!Object.hasOwn(HISTORY_IMAGE_MIME_TO_EXT, detected)) return { error: 'media_not_found' }
            return { buffer, mimeType: detected, sizeBytes: buffer.length }
        }
    }
    return { error: 'media_not_found' }
}

export async function hasBoundMobileAccount(memoryUserId, {
    accountStore = null,
    accountDbFile = MOBILE_ACCOUNT_DB_FILE
} = {}) {
    const clean = String(memoryUserId || '').trim()
    if (!clean) return false
    if (clean.startsWith('mobile_')) return true
    if (!/^\d{5,12}$/.test(clean)) return false
    if (!accountStore && !fs.existsSync(accountDbFile)) return false
    try {
        const store = accountStore || getMobileAccountStore()
        const account = await store.getAccountForQq(clean)
        return Boolean(account)
    } catch {
        return false
    }
}

export async function saveCrossPlatformImagesForOwner(owner, items = [], {
    category = 'user',
    accountStore = null,
    accountDbFile = MOBILE_ACCOUNT_DB_FILE,
    picturesDir = DEFAULT_HISTORY_PICTURES_DIR,
    aiPicturesDir = DEFAULT_HISTORY_AI_PICTURES_DIR,
    skipBoundCheck = false,
    logger = null,
    logPrefix = '[AI-Plugin]'
} = {}) {
    if (!owner || !Array.isArray(items) || items.length === 0) return []
    if (!skipBoundCheck && !await hasBoundMobileAccount(owner, { accountStore, accountDbFile })) {
        return []
    }
    const dirs = { picturesDir, aiPicturesDir }
    const saved = []
    for (const item of items) {
        if (!item) continue
        let buffer = Buffer.isBuffer(item.buffer) ? item.buffer : null
        let mimeType = item.mimeType || item.mime_type || ''
        if (!buffer && item.inline_data?.data) {
            try {
                buffer = Buffer.from(String(item.inline_data.data), 'base64')
                mimeType = mimeType || item.inline_data.mime_type || ''
            } catch {
                buffer = null
            }
        }
        if (!buffer || buffer.length === 0) continue
        try {
            const ref = await savePictureForOwner(owner, buffer, mimeType, item.caption || '', category, dirs)
            if (ref) saved.push(ref)
        } catch (error) {
            logger?.warn?.(`${logPrefix} 保存跨端历史图片失败: ${error?.message || error}`)
        }
    }
    return saved
}
