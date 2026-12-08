FROM node:22-alpine
WORKDIR /app
COPY server.js metrics.js config.example.json ./
COPY public ./public
ENV PORT=3000
EXPOSE 3000
# Run unprivileged. ./config must be writable by uid 1000 (the node user).
USER node
# Probes loopback with Host: localhost (alpine has no curl). If HOST is set to a specific
# non-loopback address the server does not listen on 127.0.0.1 and this check will fail.
HEALTHCHECK --interval=30s --timeout=3s --retries=3 CMD node -e "require('http').get('http://127.0.0.1:'+(process.env.PORT||3000)+'/healthz',{headers:{host:'localhost'}},r=>process.exit(r.statusCode===200?0:1)).on('error',()=>process.exit(1))"
CMD ["node", "server.js"]
