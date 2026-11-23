import "./styles.css";
import { StrictMode } from "react";
import { createRoot } from "react-dom/client";
import { createApiClient } from "./api/client";
import { createQueryClient } from "./api/queries";
import { App } from "./app";
import { createAppRouter } from "./router";

const container = document.getElementById("root");
if (container === null) {
  throw new Error("index.html is missing the #root element");
}

const api = createApiClient();
const queryClient = createQueryClient();
const router = createAppRouter({ api, queryClient });

createRoot(container).render(
  <StrictMode>
    <App api={api} queryClient={queryClient} router={router} />
  </StrictMode>,
);
