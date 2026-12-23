const { PrismaClient } = require('@prisma/client'); console.log('models', typeof new PrismaClient({ datasourceUrl: 'postgresql://x' }).author.findMany)
