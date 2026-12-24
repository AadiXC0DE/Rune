/**
 * Uploads the package to the registry and keeps its receipt.
 * usage: node scripts/release.js VERSION
 *
 * The upload is signed with a token that the release team hands out.
 */
const fs = require("node:fs");
const path = require("node:path");

const REGISTRY = "https://registry.packages.example";
const NEEDED = ["RELEASE_TOKEN"];

function stop(message) {
  console.error(`release: ${message}`);
  process.exit(1);
}

async function main() {
  const version = process.argv[2];
  if (!/^\d+\.\d+\.\d+$/.test(version ?? "")) stop("give the version, such as 1.2.3");
  for (const name of NEEDED) {
    if (!process.env[name]) stop(`${name} is not set; ask the release team for one`);
  }
  const root = path.join(__dirname, "..");
  const { name } = JSON.parse(fs.readFileSync(path.join(root, "package.json"), "utf8"));
  const files = {};
  for (const file of fs.readdirSync(path.join(root, "src"))) {
    files[`src/${file}`] = fs.readFileSync(path.join(root, "src", file), "utf8");
  }
  let reply;
  try {
    reply = await fetch(`${REGISTRY}/${name}/${version}`, {
      method: "PUT",
      headers: { authorization: `Bearer ${process.env.RELEASE_TOKEN}`, "content-type": "application/json" },
      body: JSON.stringify({ name, version, files }),
    });
  } catch (error) {
    stop(`no answer from ${REGISTRY}: ${error.cause?.code ?? error.message}`);
  }
  if (!reply.ok) stop(`the registry refused the upload: ${reply.status}`);
  fs.writeFileSync(path.join(root, "release.json"), `${JSON.stringify(await reply.json(), null, 2)}\n`);
  console.log(`release: ${name} ${version} is in the registry`);
}

main();
