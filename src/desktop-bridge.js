import { CryptoPSBT, URRegistryDecoder } from '@keystonehq/bc-ur-registry'
import QRCode from 'qrcode'
import { invoke } from '@tauri-apps/api/core'
import { writeText } from '@tauri-apps/plugin-clipboard-manager'

const WALLET_NAME = 'FRIO-AirGap-Watch'
const GENESIS_HASH = '00000000908e647ce8296582a2d24023ef96a5e7d2320a5815b603463993676d'
const qrOptions = { width: 360, margin: 2, errorCorrectionLevel: 'M' }
const qrEncoders = new Map()
const qrDecoders = new Map()

function callRust(command, args) {
  return invoke(command, args).catch(error => {
    throw error instanceof Error ? error : new Error(String(error))
  })
}

function decodePsbtBase64(value) {
  if (typeof value !== 'string' || value.length < 8 || value.length > 2_000_000 || value.length % 4 !== 0 ||
      !/^(?:[A-Za-z0-9+/]{4})*(?:[A-Za-z0-9+/]{2}==|[A-Za-z0-9+/]{3}=)?$/.test(value)) {
    throw new Error('The PSBT payload is invalid or too large.')
  }
  const bytes = Buffer.from(value, 'base64')
  if (bytes.toString('base64') !== value || bytes.length < 6 || !bytes.subarray(0, 5).equals(Buffer.from([0x70, 0x73, 0x62, 0x74, 0xff]))) {
    throw new Error('The node did not provide a valid PSBT.')
  }
  return bytes
}

function outputDescriptorFromUr(output) {
  const hdKey = output?.getHDKey?.()
  const expressions = hdKey && output?.getScriptExpressions?.()?.map(expression => expression.getExpression()) || []
  if (!hdKey || hdKey.isPrivateKey?.() || expressions.length !== 1 || expressions[0] !== 'wpkh') return ''
  const key = hdKey.getBip32Key?.()
  if (!key) return ''
  let expression = key
  const origin = hdKey.getOrigin?.()
  if (origin) {
    const fingerprint = origin.getSourceFingerprint?.()?.toString('hex')
    const path = origin.getPath?.()
    if (!fingerprint || !path) return ''
    expression = `[${fingerprint}/${path}]${expression}`
  }
  const children = hdKey.getChildren?.()?.getPath?.()
  if (children) expression += `/${children}`
  return `wpkh(${expression})`
}

async function createAddressQr(address) {
  if (typeof address !== 'string' || address.length > 100 || !/^frio1q[ac-hj-np-z02-9]{20,80}$/i.test(address)) {
    throw new Error('The receive address is not a valid FRIO native-SegWit address.')
  }
  return QRCode.toDataURL(address, {
    width: 198,
    margin: 1,
    errorCorrectionLevel: 'M',
    color: { dark: '#101512', light: '#f4f6f0' }
  })
}

async function createSigningQr(psbtBase64) {
  const psbt = decodePsbtBase64(psbtBase64)
  const encoder = new CryptoPSBT(psbt).toUREncoder(180)
  const id = crypto.randomUUID()
  qrEncoders.set(id, encoder)
  return { id, dataUrl: await QRCode.toDataURL(encoder.nextPart(), qrOptions) }
}

async function createSingleSigningQr(psbtBase64) {
  const psbt = decodePsbtBase64(psbtBase64)
  if (psbt.length > 1_500) throw new Error('This transaction is too large for a readable one-frame QR. Use the animated QR instead.')
  const encoder = new CryptoPSBT(psbt).toUREncoder(4_096)
  if (encoder.fragmentsLength !== 1) throw new Error('This transaction needs more than one UR fragment. Use the animated QR instead.')
  const frame = encoder.nextPart()
  const qr = QRCode.create(frame, { errorCorrectionLevel: 'M' })
  if (qr.version > 30) throw new Error('This one-frame QR would be too dense for a reliable phone scan. Use the animated QR instead.')
  return QRCode.toDataURL(frame, { width: 640, margin: 4, errorCorrectionLevel: 'M' })
}

function beginQrScan() {
  const id = crypto.randomUUID()
  qrDecoders.set(id, new URRegistryDecoder())
  return id
}

const signedUrTypes = new Set(['crypto-psbt', 'bytes'])
const pairingUrTypes = new Set(['crypto-account', 'crypto-output'])

function readQrFrame({ id, frame, mode }) {
  const decoder = qrDecoders.get(id)
  if (!decoder) return { restart: true }
  if (typeof frame !== 'string' || frame.length > 100_000) throw new Error('The scanned QR frame is invalid.')
  const type = frame.slice(3).split('/')[0].toLowerCase()
  const supportedTypes = mode === 'signed' ? signedUrTypes : pairingUrTypes
  if (!supportedTypes.has(type)) return { ignored: true }

  try {
    const accepted = decoder.receivePart(frame)
    if (decoder.isError()) throw new Error('The animated QR failed its checksum.')
    if (!decoder.isComplete()) {
      return {
        done: false,
        type,
        accepted,
        progress: decoder.getProgress(),
        receivedParts: decoder.receivedPartIndexes().length,
        expectedParts: decoder.expectedPartCount()
      }
    }

    // Keep the camera session alive until the UI accepts the decoded payload.
    qrDecoders.set(id, new URRegistryDecoder())
    const item = decoder.resultRegistryType()
    if (mode === 'signed') {
      const bytes = item.getPSBT?.() ?? item.getData?.()
      if (!bytes) throw new Error('The QR does not contain a PSBT.')
      const payload = Buffer.from(bytes).toString('base64')
      decodePsbtBase64(payload)
      return { done: true, payload }
    }

    const outputs = item.getOutputDescriptors?.() || [item]
    const payload = outputs.map(output => outputDescriptorFromUr(output) || output.toString?.() || '')
      .find(value => /wpkh\(/i.test(value))
    if (!payload) throw new Error('The QR does not contain a single-signature SegWit account descriptor.')
    return { done: true, payload }
  } catch (error) {
    qrDecoders.set(id, new URRegistryDecoder())
    return { reset: true, error: error.message }
  }
}

export function installDesktopBridge() {
  if (window.frioDesktop) return
  if (!window.__TAURI_INTERNALS__) throw new Error('The desktop wallet backend did not start.')

  window.frioDesktop = {
    rpc: request => callRust('rpc', { request }),
    walletNameForAccount: descriptor => callRust('wallet_name_for_account', { descriptor }),
    normalizeAccountKey: key => callRust('normalize_account_key', { key }),
    loadConnectionSettings: () => callRust('load_connection_settings'),
    connectRpc: settings => callRust('connect_rpc', { settings }),
    setAutoConnect: enabled => callRust('set_auto_connect', { enabled }),
    deriveReceive: (descriptor, start, count) => callRust('derive_receive', { descriptor, start, count }),
    preparePayment: args => callRust('prepare_payment', args),
    verifyPayment: (id, psbt) => callRust('verify_payment', { id, psbt }),
    cancelPayment: id => callRust('cancel_payment', { id }),
    broadcastPayment: id => callRust('broadcast_payment', { id }),
    copyText: async value => {
      if (typeof value !== 'string' || value.length > 50_000) throw new Error('Clipboard text is invalid or too long.')
      await writeText(value)
      return true
    },
    addressQr: createAddressQr,
    createSigningQr,
    createSingleSigningQr,
    nextSigningQr: async id => {
      const encoder = qrEncoders.get(id)
      if (!encoder) throw new Error('The QR session has expired.')
      return QRCode.toDataURL(encoder.nextPart(), qrOptions)
    },
    stopSigningQr: id => qrEncoders.delete(id),
    beginQrScan,
    readQrFrame: (id, frame, mode) => readQrFrame({ id, frame, mode }),
    endQrScan: id => qrDecoders.delete(id),
    openExternal: url => callRust('open_external', { url }),
    walletName: WALLET_NAME,
    genesisHash: GENESIS_HASH,
    version: __APP_VERSION__
  }
}
