import { describe, it, expect } from 'vitest'
import { appKeyStatus, fingerprintMatches, parseExpectedFingerprint } from '@/lib/appTrust'

const FINGERPRINT = '12345 67890 12345 67890 12345 67890 12345 67890 12345 67890 12345 67890'

describe('parseExpectedFingerprint', () => {
  it('is null when nothing is configured', () => {
    expect(parseExpectedFingerprint(undefined)).toBeNull()
    expect(parseExpectedFingerprint('   ')).toBeNull()
  })

  it('keeps the digits whatever the grouping', () => {
    expect(parseExpectedFingerprint(' 12345 67890\n')).toBe('1234567890')
    expect(parseExpectedFingerprint('12345-67890')).toBe('1234567890')
  })
})

describe('fingerprintMatches', () => {
  it('accepts any fingerprint when none is expected', () => {
    expect(fingerprintMatches(null, FINGERPRINT)).toBe(true)
  })

  it('compares digits only', () => {
    expect(fingerprintMatches(parseExpectedFingerprint(FINGERPRINT.replace(/ /g, '')), FINGERPRINT)).toBe(true)
  })

  it('rejects another fingerprint and a truncated one', () => {
    expect(fingerprintMatches(parseExpectedFingerprint(FINGERPRINT.replace('1', '2')), FINGERPRINT)).toBe(false)
    expect(fingerprintMatches(parseExpectedFingerprint('12345'), FINGERPRINT)).toBe(false)
  })
})

describe('appKeyStatus', () => {
  it('waits for the application key before asking', () => {
    expect(appKeyStatus('pending', undefined, null)).toBe('waiting')
    expect(appKeyStatus('pending', FINGERPRINT, null)).toBe('pending')
  })

  it('follows the decision once the key is known', () => {
    expect(appKeyStatus('accepted', FINGERPRINT, null)).toBe('accepted')
    expect(appKeyStatus('refused', FINGERPRINT, null)).toBe('refused')
    expect(appKeyStatus('refused', undefined, null)).toBe('refused')
  })

  it('reports a mismatch whatever the decision', () => {
    const expected = parseExpectedFingerprint('99999')
    expect(appKeyStatus('pending', FINGERPRINT, expected)).toBe('mismatch')
    expect(appKeyStatus('accepted', FINGERPRINT, expected)).toBe('mismatch')
    expect(appKeyStatus('refused', FINGERPRINT, expected)).toBe('mismatch')
  })

  it('accepts the expected fingerprint', () => {
    expect(appKeyStatus('accepted', FINGERPRINT, parseExpectedFingerprint(FINGERPRINT))).toBe('accepted')
  })
})
