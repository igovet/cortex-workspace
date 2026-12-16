//! Generic MCP server over stdio (newline-delimited JSON-RPC 2.0). No domain knowledge.
mod catalogue;
mod schema;
mod server;

pub use catalogue::{Catalogue, CatalogueError, ToolDef};
pub use schema::{validate, SchemaError};
pub use server::{serve_stdio, Server, ToolError, ToolHandler, ToolOutput};
