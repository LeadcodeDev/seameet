# React + TypeScript + Vite

This template provides a minimal setup to get React working in Vite with HMR and some ESLint rules.

Currently, two official plugins are available:

- [@vitejs/plugin-react](https://github.com/vitejs/vite-plugin-react/blob/main/packages/plugin-react) uses [Oxc](https://oxc.rs)
- [@vitejs/plugin-react-swc](https://github.com/vitejs/vite-plugin-react/blob/main/packages/plugin-react-swc) uses [SWC](https://swc.rs/)

## React Compiler

The React Compiler is not enabled on this template because of its impact on dev & build performances. To add it, see [this documentation](https://react.dev/learn/react-compiler/installation).

## Expanding the ESLint configuration

If you are developing a production application, we recommend updating the configuration to enable type-aware lint rules:

```js
export default defineConfig([
  globalIgnores(['dist']),
  {
    files: ['**/*.{ts,tsx}'],
    extends: [
      // Other configs...

      // Remove tseslint.configs.recommended and replace with this
      tseslint.configs.recommendedTypeChecked,
      // Alternatively, use this for stricter rules
      tseslint.configs.strictTypeChecked,
      // Optionally, add this for stylistic rules
      tseslint.configs.stylisticTypeChecked,

      // Other configs...
    ],
    languageOptions: {
      parserOptions: {
        project: ['./tsconfig.node.json', './tsconfig.app.json'],
        tsconfigRootDir: import.meta.dirname,
      },
      // other options...
    },
  },
])
```

You can also install [eslint-plugin-react-x](https://github.com/Rel1cx/eslint-react/tree/main/packages/plugins/eslint-plugin-react-x) and [eslint-plugin-react-dom](https://github.com/Rel1cx/eslint-react/tree/main/packages/plugins/eslint-plugin-react-dom) for React-specific lint rules:

```js
// eslint.config.js
import reactX from 'eslint-plugin-react-x'
import reactDom from 'eslint-plugin-react-dom'

export default defineConfig([
  globalIgnores(['dist']),
  {
    files: ['**/*.{ts,tsx}'],
    extends: [
      // Other configs...
      // Enable lint rules for React
      reactX.configs['recommended-typescript'],
      // Enable lint rules for React DOM
      reactDom.configs.recommended,
    ],
    languageOptions: {
      parserOptions: {
        project: ['./tsconfig.node.json', './tsconfig.app.json'],
        tsconfigRootDir: import.meta.dirname,
      },
      // other options...
    },
  },
])
```

## Recording

The example server records rooms per speaker. A host starts and stops a recording with the Record button. In the open and shared-secret modes the host is whoever opens the page with `#token=<SEAMEET_HOST_TOKEN>` in the URL; see "Authentication and roles" in the root README. By default recordings go to the filesystem.

| Variable | Meaning | Default |
|---|---|---|
| `SEAMEET_RECORDING_DIR` | Filesystem sink root | `recordings` (`/var/lib/seameet/recordings` in the server image) |
| `SEAMEET_RECORDING_S3_BUCKET` | S3 bucket (requires `--features s3`) | unset |
| `SEAMEET_RECORDING_S3_ENDPOINT` | Custom endpoint, for example `http://127.0.0.1:9000` | unset |
| `SEAMEET_RECORDING_S3_REGION` | Signing region | `us-east-1` |
| `SEAMEET_RECORDING_S3_ACCESS_KEY_ID` | Access key id | unset |
| `SEAMEET_RECORDING_S3_SECRET_ACCESS_KEY` | Secret access key | unset |
| `SEAMEET_RECORDING_S3_PREFIX` | Key prefix | unset |

S3 is used only when the bucket and both keys are set. To try it against a local RustFS:

```bash
docker compose up -d rustfs && docker compose run --rm rustfs-init
SEAMEET_RECORDING_S3_BUCKET=seameet \
SEAMEET_RECORDING_S3_ENDPOINT=http://127.0.0.1:9000 \
SEAMEET_RECORDING_S3_ACCESS_KEY_ID=seameet \
SEAMEET_RECORDING_S3_SECRET_ACCESS_KEY=seameet-secret \
SEAMEET_ALLOW_UNAUTHENTICATED=true \
SEAMEET_HOST_TOKEN=change-me \
cargo run -p meet --features s3
```

## Docker endpoints

Build args `VITE_WS_URL` and `VITE_HTTP_URL` set where the bundle connects (default `wss://<host>:3001` and `https://<host>:3002`); at run time `SEAMEET_CONNECT_SRC` sets the CSP `connect-src` entries. See `deploy/README.md` in the repository root for a setup behind a TLS proxy on port 443.
