const { PrismaClient } = require('db'); console.log('models', typeof new PrismaClient({ datasourceUrl: 'postgresql://x' }).author.findMany)
