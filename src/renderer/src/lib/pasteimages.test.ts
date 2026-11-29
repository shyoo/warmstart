import { describe, expect, it } from 'vitest'
import { encodeImageWithinBudget, extractClipboardImages, isImageFile, MAX_EDGE, MAX_UPLOAD_IMAGE_BYTES } from './pasteimages'

function fakeFile(name: string, type: string): File {
  return { name, type } as File
}

function fakeBlob(size: number): Blob {
  return { size } as Blob
}

describe('paste image file detection', () => {
  it('recognises image MIME types and empty-MIME image filenames from file managers', () => {
    expect(isImageFile(fakeFile('clipboard.png', 'image/png'))).toBe(true)
    expect(isImageFile(fakeFile('photo.JPG', ''))).toBe(true)
    expect(isImageFile(fakeFile('clip.webp', ''))).toBe(true)
    expect(isImageFile(fakeFile('notes.pdf', ''))).toBe(false)
    expect(isImageFile(fakeFile('notes.pdf', 'application/pdf'))).toBe(false)
  })

  it('prefers clipboardData.items via getAsFile(), including empty-type image files, and falls back to .files', () => {
    const shot = fakeFile('image.png', 'image/png')
    const explorerCopy = fakeFile('stack-example.png', '')
    const textItem = { kind: 'string', type: 'text/plain', getAsFile: () => null }
    expect(
      extractClipboardImages({
        items: [textItem, { kind: 'file', type: 'image/png', getAsFile: () => shot }],
        files: []
      })
    ).toEqual([shot])

    expect(
      extractClipboardImages({
        items: [{ kind: 'file', type: '', getAsFile: () => explorerCopy }],
        files: []
      })
    ).toEqual([explorerCopy])

    expect(
      extractClipboardImages({
        items: [],
        files: [shot, fakeFile('readme.txt', 'text/plain')]
      })
    ).toEqual([shot])
  })
})

describe('encodeImageWithinBudget', () => {
  it('keeps crisp lossless PNG when the 1568px PNG fits inside the upload budget', async () => {
    const calls: string[] = []
    const result = await encodeImageWithinBudget(
      { width: 3840, height: 2160 },
      async (width, height, mediaType) => {
        calls.push(`${width}x${height}:${mediaType}`)
        return fakeBlob(400_000)
      }
    )
    expect(result.mediaType).toBe('image/png')
    expect(result.width).toBe(MAX_EDGE)
    expect(result.height).toBe(Math.round(2160 * (MAX_EDGE / 3840)))
    expect(calls).toEqual([`${result.width}x${result.height}:image/png`])
  })

  it('falls back to JPEG when lossless PNG of a photo screenshot exceeds the upload budget', async () => {
    const calls: Array<{ width: number; height: number; mediaType: string; quality?: number }> = []
    const result = await encodeImageWithinBudget(
      { width: 2000, height: 1500 },
      async (width, height, mediaType, quality) => {
        calls.push({ width, height, mediaType, quality })
        if (mediaType === 'image/png') return fakeBlob(MAX_UPLOAD_IMAGE_BYTES + 900_000)
        if (quality === 0.92) return fakeBlob(MAX_UPLOAD_IMAGE_BYTES + 100_000)
        return fakeBlob(650_000)
      }
    )
    expect(result.mediaType).toBe('image/jpeg')
    expect(result.blob.size).toBe(650_000)
    expect(result.width).toBe(MAX_EDGE)
    expect(calls.map((c) => `${c.mediaType}:${c.quality ?? '-'}`)).toEqual([
      'image/png:-',
      'image/jpeg:0.92',
      'image/jpeg:0.85'
    ])
  })

  it('scales dimensions down when JPEG at MAX_EDGE still exceeds the budget', async () => {
    const result = await encodeImageWithinBudget(
      { width: 1568, height: 1568 },
      async (width, _height, mediaType) => {
        if (mediaType === 'image/png') return fakeBlob(4_000_000)
        if (width >= 1568) return fakeBlob(2_700_000)
        return fakeBlob(1_200_000)
      }
    )
    expect(result.mediaType).toBe('image/jpeg')
    expect(result.width).toBe(Math.round(1568 * 0.75))
    expect(result.blob.size).toBe(1_200_000)
  })
})
