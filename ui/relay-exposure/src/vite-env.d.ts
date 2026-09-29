/// <reference types="vite/client" />

interface ImportMetaEnv {
  /** Base URL of the `relay-fleet` service. Default: http://127.0.0.1:5184 */
  readonly VITE_FLEET_URL?: string;
}

interface ImportMeta {
  readonly env: ImportMetaEnv;
}
