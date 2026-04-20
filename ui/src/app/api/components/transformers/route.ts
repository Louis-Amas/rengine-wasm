import { proxy } from "@/lib/api";

export const dynamic = "force-dynamic";

export async function GET() {
  return proxy("/components/transformers");
}
