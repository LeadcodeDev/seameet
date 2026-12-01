const ADJECTIVES = [
  'blue', 'red', 'green', 'happy', 'calm', 'bold', 'warm', 'cool',
  'fast', 'soft', 'bright', 'dark', 'fresh', 'wild', 'kind', 'free',
]

const NOUNS = [
  'cat', 'dog', 'fox', 'owl', 'bear', 'wolf', 'hawk', 'deer',
  'lion', 'fish', 'duck', 'frog', 'swan', 'crow', 'moth', 'seal',
]

const ALPHABET = 'abcdefghijkmnpqrstuvwxyz23456789'

/** Random bits in the suffix of a room code. */
export const ROOM_CODE_RANDOM_BITS = 65

/**
 * A readable room code such as `calm-fox-k3x9...`: two words for the eye,
 * then 13 characters of a 32-letter alphabet (65 bits) from
 * `crypto.getRandomValues`, so codes cannot be guessed.
 */
export function generateRoomCode(): string {
  const bytes = crypto.getRandomValues(new Uint8Array(15))
  const suffix = Array.from(bytes.subarray(2), b => ALPHABET[b & 31]).join('')
  return `${ADJECTIVES[bytes[0] & 15]}-${NOUNS[bytes[1] & 15]}-${suffix}`
}

export const ROOM_CODE_PARAM = 'room'

export function lobbyPath(code: string): string {
  return `/?${new URLSearchParams({ [ROOM_CODE_PARAM]: code })}`
}
