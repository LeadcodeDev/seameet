import { describe, it, expect } from 'vitest'
import { pausedVideoIds, sameIds, VideoSubscriptionTracker } from '@/lib/videoSubscription'

describe('pausedVideoIds', () => {
  it('returns sorted peers that are not visible', () => {
    expect(pausedVideoIds(['c', 'a', 'b', 'd'], new Set(['b']))).toEqual(['a', 'c', 'd'])
  })

  it('returns empty when all are visible', () => {
    expect(pausedVideoIds(['a', 'b'], new Set(['a', 'b']))).toEqual([])
  })

  it('ignores visible ids that are not peers', () => {
    expect(pausedVideoIds(['a'], new Set(['zzz']))).toEqual(['a'])
  })
})

describe('sameIds', () => {
  it('compares element-wise', () => {
    expect(sameIds([], [])).toBe(true)
    expect(sameIds(['a', 'b'], ['a', 'b'])).toBe(true)
    expect(sameIds(['a', 'b'], ['a', 'c'])).toBe(false)
    expect(sameIds(['a'], ['a', 'b'])).toBe(false)
  })
})

describe('VideoSubscriptionTracker', () => {
  it('emits once for an unchanged list, including the empty one', () => {
    const t = new VideoSubscriptionTracker()
    expect(t.next([])).toEqual([])
    expect(t.next([])).toBeNull()
    expect(t.next(['a'])).toEqual(['a'])
    expect(t.next(['a'])).toBeNull()
    expect(t.next([])).toEqual([])
  })

  it('emits again after reset', () => {
    const t = new VideoSubscriptionTracker()
    t.next(['a'])
    t.reset()
    expect(t.next(['a'])).toEqual(['a'])
  })
})
