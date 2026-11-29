import React, { useCallback, useRef, useState } from 'react'
import { rpc } from './daemon.js'
import { formatPoolBytes } from './format.js'
import { errorMessage } from '@shared/errors.js'
import { PaperclipIcon } from '../components/UiIcons'

/**
 * Pasting, dropping, and selecting attachments in a composer.
 *
 * ⛔ **Downscaled in the renderer, before a byte leaves it.** The vendor's own recommendation is
 * 1568px on the longest edge, and for a full-screen grab that is the difference between roughly 1.1k
 * and 4k input tokens on every run that carries it — paid again on each re-delivery after a
 * preemption. A screenshot is also the one attachment nobody ever needs at native resolution.
 *
 * ⛔ **One image per upload call.** `MAX_BODY_BYTES` on the loopback daemon is 16 MB (`remote` stays
 * 4 MB); eight pasted screenshots are eight requests rather than one oversized batch, and images
 * are kept under `MAX_UPLOAD_IMAGE_BYTES` so every screenshot/photo fits comfortably in one call.
 */

/** The longest edge we will send. The vendor's own number, not a guess. */
export const MAX_EDGE = 1568

/** Target ceiling for re-encoded pasted/dropped images (~3.3 MB in base64 JSON, well under 4 MB). */
export const MAX_UPLOAD_IMAGE_BYTES = 2_500_000

/** Raw non-image file ceiling, matching `MAX_BYTES` in `src/daemon/attachments.ts`. */
export const MAX_FILE_BYTES = 10 * 1024 * 1024

/** Per message, matching the daemon's own limit so the refusal happens where somebody can read it. */
export const MAX_ATTACHMENTS = 8
/** @deprecated Use MAX_ATTACHMENTS; retained for existing image-only callers. */
export const MAX_IMAGES = MAX_ATTACHMENTS

export type EncodedImageType = 'image/png' | 'image/jpeg'

const IMAGE_FILE_EXT_RE = /\.(png|jpe?g|webp|gif|bmp|avif)$/i

/** True when a clipboard/dropped/selected file is an image, including empty-MIME Explorer pastes. */
export function isImageFile(file: Pick<File, 'type' | 'name'>): boolean {
  return file.type.startsWith('image/') || (!file.type && IMAGE_FILE_EXT_RE.test(file.name))
}

/**
 * Extract pasted image files from a ClipboardEvent payload.
 *
 * ⛔ Prefers `clipboardData.items` via `getAsFile()` over `clipboardData.files`: screenshots copied
 * from a browser or snipping tool arrive as items with no entry in `.files` on some platforms, while
 * copied Explorer files may arrive with an empty `item.type` or only in `.files`.
 */
export function extractClipboardImages(
  clipboardData: {
    items?: ArrayLike<{ kind: string; type: string; getAsFile(): File | null }>
    files?: ArrayLike<File>
  } | null | undefined
): File[] {
  const fromItems = Array.from(clipboardData?.items ?? [])
    .filter((i) => i.kind === 'file')
    .map((i) => ({ itemType: i.type, file: i.getAsFile() }))
    .filter((entry): entry is { itemType: string; file: File } => entry.file !== null)
    .filter(({ itemType, file }) => itemType.startsWith('image/') || isImageFile(file))
    .map(({ file }) => file)
  if (fromItems.length > 0) return fromItems
  return Array.from(clipboardData?.files ?? []).filter(isImageFile)
}

export interface PastedImage {
  /** The attachment row's id, which is what `task.create` and `task.message` are given. */
  id: string
  /** A `data:` URL of the downscaled bytes, for the chip. Never round-trips to the daemon. */
  preview: string | null
  name?: string
  width: number
  height: number
  bytes: number
}

/**
 * Shrink to `MAX_EDGE` on the longest side and encode within `maxBytes`.
 *
 * ⚠️ Keeps crisp lossless PNG whenever it fits (`<= maxBytes`, which covers normal UI/text
 * screenshots and small test fixtures). Photo-heavy screenshots or pasted photos whose lossless PNG
 * would exceed the RPC upload budget fall back to high-quality JPEG so they never hit 413/reset.
 */
export async function encodeImageWithinBudget(
  bitmap: { width: number; height: number },
  render: (
    width: number,
    height: number,
    mediaType: EncodedImageType,
    quality?: number
  ) => Promise<Blob | null>,
  maxBytes = MAX_UPLOAD_IMAGE_BYTES
): Promise<{ blob: Blob; mediaType: EncodedImageType; width: number; height: number }> {
  const baseScale = Math.min(1, MAX_EDGE / Math.max(bitmap.width, bitmap.height))
  const width = Math.max(1, Math.round(bitmap.width * baseScale))
  const height = Math.max(1, Math.round(bitmap.height * baseScale))

  const png = await render(width, height, 'image/png')
  if (!png) throw new Error('the image could not be re-encoded')
  if (png.size <= maxBytes) return { blob: png, mediaType: 'image/png', width, height }

  for (const quality of [0.92, 0.85, 0.75, 0.6]) {
    const jpeg = await render(width, height, 'image/jpeg', quality)
    if (jpeg && jpeg.size <= maxBytes) return { blob: jpeg, mediaType: 'image/jpeg', width, height }
  }

  for (const factor of [0.75, 0.5, 0.35]) {
    const w = Math.max(1, Math.round(width * factor))
    const h = Math.max(1, Math.round(height * factor))
    for (const quality of [0.8, 0.65]) {
      const jpeg = await render(w, h, 'image/jpeg', quality)
      if (jpeg && jpeg.size <= maxBytes) return { blob: jpeg, mediaType: 'image/jpeg', width: w, height: h }
    }
  }

  throw new Error('the image is too large to upload even after compression')
}

async function downscale(
  file: File
): Promise<{ blob: Blob; mediaType: EncodedImageType; width: number; height: number }> {
  const bitmap = await createImageBitmap(file)
  try {
    return await encodeImageWithinBudget(bitmap, async (width, height, mediaType, quality) => {
      const canvas = document.createElement('canvas')
      canvas.width = width
      canvas.height = height
      const ctx = canvas.getContext('2d')
      if (!ctx) throw new Error('this window cannot draw to a canvas, so an image cannot be resized')
      if (mediaType === 'image/jpeg') {
        ctx.fillStyle = '#ffffff'
        ctx.fillRect(0, 0, width, height)
      }
      ctx.drawImage(bitmap, 0, 0, width, height)
      return await new Promise<Blob | null>((resolve) => canvas.toBlob(resolve, mediaType, quality))
    })
  } finally {
    bitmap.close()
  }
}

export function toBase64(bytes: ArrayBuffer): string {
  // ⚠️ In chunks. `String.fromCharCode(...huge)` overflows the argument list on a megabyte of
  // pixels — exactly the size these are — and fails as a RangeError nobody would connect to having
  // pasted a screenshot.
  const view = new Uint8Array(bytes)
  let binary = ''
  for (let i = 0; i < view.length; i += 0x8000) {
    binary += String.fromCharCode(...view.subarray(i, i + 0x8000))
  }
  return btoa(binary)
}

export interface PasteImages {
  images: PastedImage[]
  /** Null unless the last attempt failed. Shown next to the composer, never swallowed. */
  error: string | null
  busy: boolean
  accept: (files: File[]) => Promise<void>
  /** Wire to `onPaste` on the textarea. */
  onPaste: (e: React.ClipboardEvent) => void
  /** Wire to `onDrop`. `onDragOver` must call `preventDefault` or the drop never fires. */
  onDrop: (e: React.DragEvent) => void
  onDragOver: (e: React.DragEvent) => void
  addFiles: (files: File[]) => Promise<void>
  addFolders: () => Promise<void>
  remove: (id: string) => void
  /** After a successful submit. Does not delete the uploads — the message now owns them. */
  clear: () => void
  /** What to hand `task.create` / `task.message`. */
  ids: string[]
}

/**
 * ⚠️ Uploaded on paste, not on submit. The upload is what turns clipboard bytes into an id, and an
 * id is the only thing the two forms can carry; doing it at submit time would put a visible pause
 * between pressing the button and the task existing. An upload whose form is then abandoned is
 * collected by the daemon's `prunePending`.
 */
export function usePastedImages(
  /**
   * Attachments this composer already had, from a scratch it is being restored from.
   *
   * ⚠️ Read once, at first render. These are ids of uploads that already happened — nothing is
   * re-sent — and re-seeding them later would fight whatever the operator has done since. A
   * restored image has no `preview`, because previews are deliberately not persisted; see
   * `composerscratch.ts`.
   */
  initial: PastedImage[] = []
): PasteImages {
  const [images, setImages] = useState<PastedImage[]>(initial)
  const [error, setError] = useState<string | null>(null)
  const [busy, setBusy] = useState(false)
  // ⚠️ A ref alongside the state, because the upload loop is async and `images` in its closure is
  // whatever it was when the paste started. The cap has to be counted against what is really there.
  const count = useRef(initial.length)

  const accept = useCallback(async (files: File[]) => {
    const pictures = files.filter(isImageFile)
    if (pictures.length === 0) return
    setError(null)
    setBusy(true)
    try {
      for (const file of pictures) {
        if (count.current >= MAX_ATTACHMENTS) {
          setError(`${MAX_ATTACHMENTS} attachments is the limit for one message`)
          break
        }
        const { blob, mediaType, width, height } = await downscale(file)
        const dataBase64 = toBase64(await blob.arrayBuffer())
        const attachment = await rpc('attachment.create', {
          dataBase64,
          mediaType,
          width,
          height
        })
        count.current += 1
        setImages((current) => [
          ...current,
          {
            id: attachment.id,
            preview: `data:${mediaType};base64,${dataBase64}`,
            width,
            height,
            bytes: attachment.bytes
          }
        ])
      }
    } catch (err) {
      setError(errorMessage(err))
    } finally {
      setBusy(false)
    }
  }, [])

  const onPaste = useCallback(
    (e: React.ClipboardEvent) => {
      const files = extractClipboardImages(e.clipboardData)
      if (files.length === 0) return
      // ⚠️ Only when there is an image. A paste that is text must go on behaving exactly as it did;
      // preventing the default on every paste would break typing into the box.
      e.preventDefault()
      void accept(files)
    },
    [accept]
  )

  const onDrop = useCallback(
    (e: React.DragEvent) => {
      const files = [...(e.dataTransfer?.files ?? [])]
      if (files.length === 0) return
      e.preventDefault()
      void accept(files)
    },
    [accept]
  )

  const addFiles = useCallback(async (files: File[]) => {
    setError(null)
    setBusy(true)
    try {
      for (const file of files) {
        if (isImageFile(file)) {
          await accept([file])
          continue
        }
        if (count.current >= MAX_ATTACHMENTS) {
          throw new Error(`${MAX_ATTACHMENTS} attachments is the limit for one message`)
        }
        if (file.size > MAX_FILE_BYTES) {
          throw new Error(
            `that file is ${(file.size / 1024 / 1024).toFixed(1)} MB and the limit is ${MAX_FILE_BYTES / 1024 / 1024} MB`
          )
        }
        const attachment = await rpc('attachment.create', {
          dataBase64: toBase64(await file.arrayBuffer()),
          mediaType: file.type || 'application/octet-stream',
          name: file.name
        })
        count.current += 1
        setImages((current) => [...current, { id: attachment.id, preview: null, name: file.name, width: 0, height: 0, bytes: attachment.bytes }])
      }
    } catch (err) {
      setError(errorMessage(err))
    } finally {
      setBusy(false)
    }
  }, [accept])

  const addFolders = useCallback(async () => {
    setError(null)
    setBusy(true)
    try {
      const paths = await window.agentyard.pickFolders()
      for (const path of paths) {
        if (count.current >= MAX_ATTACHMENTS) {
          throw new Error(`${MAX_ATTACHMENTS} attachments is the limit for one message`)
        }
        const attachment = await rpc('attachment.folder', { path })
        count.current += 1
        setImages((current) => [...current, { id: attachment.id, preview: null, name: path.split(/[/\\]/).pop() ?? path, width: 0, height: 0, bytes: 0 }])
      }
    } catch (err) {
      setError(errorMessage(err))
    } finally {
      setBusy(false)
    }
  }, [])

  return {
    images,
    error,
    busy,
    accept,
    onPaste,
    onDrop,
    // ⛔ Without this the browser never fires `drop` at all — it treats the textarea as a
    // non-target and opens the file instead, which in Electron replaces the whole window.
    onDragOver: (e) => {
      if ([...(e.dataTransfer?.items ?? [])].some((i) => i.kind === 'file')) e.preventDefault()
    },
    addFiles,
    addFolders,
    remove: (id) =>
      setImages((current) => {
        const next = current.filter((i) => i.id !== id)
        count.current = next.length
        return next
      }),
    clear: () => {
      setImages([])
      setError(null)
      count.current = 0
    },
    ids: images.map((i) => i.id)
  }
}

/** The strip of thumbnails under a composer, each removable before the message is sent. */
export function ImageChips({ paste }: { paste: PasteImages }): React.JSX.Element | null {
  if (paste.images.length === 0 && !paste.error && !paste.busy) return null
  return (
    <div className="chips">
      {paste.images.map((image) => (
        <span className="chip" key={image.id}>
          {image.preview ? (
            <img className="chip-thumb" src={image.preview} alt="" />
          ) : (
            <PaperclipIcon size={13} className="chip-icon" />
          )}
          <span className="chip-meta">
            <span className="chip-name">{image.name}</span>
            <span className="chip-size dim">
              {image.preview
                ? `${image.width}×${image.height}`
                : image.bytes > 0
                  ? formatPoolBytes(image.bytes)
                  : 'Folder'}
            </span>
          </span>
          <button
            type="button"
            className="chip-x"
            title="Remove this attachment from the message"
            onClick={() => paste.remove(image.id)}
          >
            ×
          </button>
        </span>
      ))}
      {paste.busy && <span className="chip-note dim">Adding…</span>}
      {paste.error && <span className="chip-note chip-note--bad">{paste.error}</span>}
    </div>
  )
}
