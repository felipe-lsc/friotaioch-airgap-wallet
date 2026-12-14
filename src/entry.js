import QrScanner from 'qr-scanner'
import { Buffer } from 'buffer'
import './ui-refinements.css'
import './desktop-theme.css'

// The AirGap libraries are shared with the Electron build and expect Buffer.
globalThis.Buffer ??= Buffer
globalThis.QrScanner = QrScanner

const { installDesktopBridge } = await import('./desktop-bridge.js')
installDesktopBridge()

const versionNode = document.querySelector('.footer-version')
if (versionNode) versionNode.textContent = `Version ${__APP_VERSION__}`

await import('./ui.js')
