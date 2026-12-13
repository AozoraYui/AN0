import assert from 'node:assert/strict'
import fs from 'node:fs/promises'
import os from 'node:os'
import path from 'node:path'
import sharp from 'sharp'

const originalCwd = process.cwd()
const tempDir = await fs.mkdtemp(path.join(os.tmpdir(), 'ai-image-gen-mobile-'))
process.chdir(tempDir)
process.env.AN0_CONFIG_DIR = path.join(tempDir, 'config')
globalThis.logger = { info() {}, warn() {}, error() {}, debug() {} }

try {
    const { Config } = await import('../utils/config.js')
    Config.enable_content_safety = false
    const { imageGenTool } = await import('../tools/image_gen.js')
    const inputImage = await sharp({
        create: { width: 24, height: 16, channels: 3, background: '#3976b8' }
    }).png().toBuffer()
    const outputImage = await sharp({
        create: { width: 32, height: 24, channels: 3, background: '#db8b38' }
    }).png().toBuffer()
    const requests = []
    const sentImages = []
    globalThis.AIPluginClient = {
        async makeRequest(type, payload, modelGroup, maxTokens, options) {
            requests.push({ type, payload, modelGroup, maxTokens, options })
            return {
                success: true,
                data: `data:image/png;base64,${outputImage.toString('base64')}`,
                platform: 'fixture'
            }
        }
    }

    const result = await imageGenTool.execute({ prompt: '画一朵蓝色的花' }, {
        platform: 'mobile_client',
        requestId: 'mobile-draw-test',
        modelGroup: 'pro',
        allowedModelGroups: ['flash', 'pro'],
        drawModelGroup: 'flash',
        allowedDrawModelGroups: ['flash', 'pro'],
        mobileImages: [{ mimeType: 'image/png', buffer: inputImage }],
        maxGeneratedImageBytes: 1024 * 1024,
        async sendImage(buffer, mimeType, caption) {
            sentImages.push({ buffer, mimeType, caption })
        }
    })

    assert.equal(result.ok, true)
    assert.equal(requests.length, 1)
    assert.equal(requests[0].type, 'image')
    assert.equal(requests[0].modelGroup, 'flash')
    assert.equal(requests[0].payload.contents[0].parts.some(part => part.inline_data?.mime_type === 'image/png'), true)
    assert.equal(sentImages.length, 1)
    assert.equal(sentImages[0].mimeType, 'image/png')
    assert.deepEqual(sentImages[0].buffer, outputImage)
    assert.match(sentImages[0].caption, /创作完成/)
    console.log('image_gen_mobile_eval: passed (selected drawing group, mobile reference image, generated image delivery)')
} finally {
    process.chdir(originalCwd)
    await fs.rm(tempDir, { recursive: true, force: true })
}
