const web = "https://olimpia.dev";

type Link = { label: string; href: string };
type Entry = Link & { hint: string };

export type Site = {
  web: string;
  nav: string;
  menu: string;
  sections: string;
  language: string;
  theme: string;
  groups: { label: string; entries: Entry[] }[];
  pricing: Link;
  docs: Link;
  login: Link;
  signup: Link;
  tagline: string;
  region: { city: string; title: string };
  columns: { label: string; links: Link[] }[];
};

const alternatives = ["Heroku", "Railway", "Render", "Vercel"];

export const sites: Record<"es" | "en", Site> = {
  es: {
    web,
    nav: "Principal",
    menu: "Abrir menú",
    sections: "Secciones",
    language: "Idioma",
    theme: "Cambiar tema",
    groups: [
      {
        label: "Producto",
        entries: [
          { label: "Cómo funciona", hint: "Del repositorio a producción.", href: `${web}/#pasos` },
          {
            label: "Plataforma",
            hint: "Apps, bases de datos, buckets y email.",
            href: `${web}/#plataforma`,
          },
          {
            label: "Agentes",
            hint: "Claude Code, Codex y otros agentes por MCP.",
            href: `${web}/#agentes`,
          },
          {
            label: "Alta disponibilidad",
            hint: "Si un servidor falla, otro continúa el servicio.",
            href: `${web}/#disponibilidad`,
          },
        ],
      },
      {
        label: "Recursos",
        entries: [
          {
            label: "Plantillas",
            hint: "n8n, Metabase, Umami y otras aplicaciones.",
            href: `${web}/plantillas`,
          },
          {
            label: "Publicar con Claude Code",
            hint: "Despliegues desde el agente, por MCP.",
            href: `${web}/claude-code`,
          },
          {
            label: "Node.js y Next.js",
            hint: "Aplicaciones de Node.js desde GitHub.",
            href: `${web}/nodejs`,
          },
          {
            label: "Python y Django",
            hint: "Django, FastAPI y Flask, sin Dockerfile.",
            href: `${web}/python`,
          },
          {
            label: "Laravel y PHP",
            hint: "Composer, colas y migraciones, sin Dockerfile.",
            href: `${web}/laravel`,
          },
          {
            label: "Docker",
            hint: "Despliegue desde un Dockerfile o una imagen.",
            href: `${web}/docker`,
          },
          {
            label: "Postgres gestionado",
            hint: "Postgres administrado, con respaldos.",
            href: `${web}/postgres`,
          },
          {
            label: "Redis gestionado",
            hint: "Caché, sesiones y colas en la red privada.",
            href: `${web}/redis`,
          },
          {
            label: "Migrar de Fly.io",
            hint: "Guía de migración paso a paso.",
            href: `${web}/migrar-de-fly`,
          },
          {
            label: "Preguntas frecuentes",
            hint: "Límites, facturación y funcionamiento.",
            href: `${web}/#preguntas`,
          },
        ],
      },
    ],
    pricing: { label: "Precios", href: `${web}/precios` },
    docs: { label: "Docs", href: "https://docs.olimpia.dev" },
    login: { label: "Iniciar sesión", href: `${web}/login` },
    signup: { label: "Crear cuenta", href: `${web}/signup` },
    tagline:
      "La nube de Buenos Aires: aplicaciones, bases de datos, buckets y email, desde la consola o por MCP.",
    region: {
      city: "Buenos Aires, Argentina",
      title: "Buenos Aires, Argentina · más regiones próximamente",
    },
    columns: [
      {
        label: "Producto",
        links: [
          { label: "Cómo funciona", href: `${web}/#pasos` },
          { label: "Plataforma", href: `${web}/#plataforma` },
          { label: "Agentes", href: `${web}/#agentes` },
          { label: "Alta disponibilidad", href: `${web}/#disponibilidad` },
          { label: "Precios", href: `${web}/precios` },
          { label: "Plantillas", href: `${web}/plantillas` },
          { label: "La nube de Buenos Aires", href: `${web}/buenos-aires` },
        ],
      },
      {
        label: "Recursos",
        links: [
          { label: "Documentación", href: "https://docs.olimpia.dev" },
          { label: "Estado del servicio", href: "https://status.olimpia.dev" },
          { label: "Preguntas", href: `${web}/#preguntas` },
          { label: "Publicar con Claude Code", href: `${web}/claude-code` },
          { label: "Node.js y Next.js", href: `${web}/nodejs` },
          { label: "Python y Django", href: `${web}/python` },
          { label: "Laravel y PHP", href: `${web}/laravel` },
          { label: "Docker", href: `${web}/docker` },
          { label: "Postgres gestionado", href: `${web}/postgres` },
          { label: "Redis gestionado", href: `${web}/redis` },
          { label: "Migrar de Fly.io", href: `${web}/migrar-de-fly` },
          ...alternatives.map((name) => ({
            label: `Alternativa a ${name}`,
            href: `${web}/alternativas/${name.toLowerCase()}`,
          })),
          { label: "hola@olimpia.dev", href: "mailto:hola@olimpia.dev" },
        ],
      },
      {
        label: "Cuenta",
        links: [
          { label: "Consola", href: `${web}/login` },
          { label: "Crear cuenta", href: `${web}/signup` },
          { label: "Términos y condiciones", href: `${web}/terminos` },
        ],
      },
    ],
  },
  en: {
    web: `${web}/en`,
    nav: "Main",
    menu: "Open menu",
    sections: "Sections",
    language: "Language",
    theme: "Toggle theme",
    groups: [
      {
        label: "Product",
        entries: [
          {
            label: "How it works",
            hint: "From repository to production.",
            href: `${web}/en#pasos`,
          },
          {
            label: "Platform",
            hint: "Apps, databases, buckets and email.",
            href: `${web}/en#plataforma`,
          },
          {
            label: "Agents",
            hint: "Claude Code, Codex and other agents over MCP.",
            href: `${web}/en#agentes`,
          },
          {
            label: "High availability",
            hint: "If a server fails, another one continues the service.",
            href: `${web}/en#disponibilidad`,
          },
        ],
      },
      {
        label: "Resources",
        entries: [
          {
            label: "Templates",
            hint: "n8n, Metabase, Umami and other applications.",
            href: `${web}/en/templates`,
          },
          {
            label: "Deploy with Claude Code",
            hint: "Deployments from the agent, over MCP.",
            href: `${web}/en/claude-code`,
          },
          {
            label: "Node.js and Next.js",
            hint: "Node.js applications from GitHub.",
            href: `${web}/en/nodejs`,
          },
          {
            label: "Python and Django",
            hint: "Django, FastAPI and Flask, no Dockerfile.",
            href: `${web}/en/python`,
          },
          {
            label: "Laravel and PHP",
            hint: "Composer, queues and migrations, no Dockerfile.",
            href: `${web}/en/laravel`,
          },
          {
            label: "Docker",
            hint: "Deployment from a Dockerfile or an image.",
            href: `${web}/en/docker`,
          },
          {
            label: "Managed Postgres",
            hint: "Managed Postgres, with backups.",
            href: `${web}/en/postgres`,
          },
          {
            label: "Managed Redis",
            hint: "Caching, sessions and queues on the private network.",
            href: `${web}/en/redis`,
          },
          {
            label: "Migrate from Fly.io",
            hint: "Step-by-step migration guide.",
            href: `${web}/en/migrate-from-fly`,
          },
          {
            label: "Frequently asked questions",
            hint: "Limits, billing and operation.",
            href: `${web}/en#preguntas`,
          },
        ],
      },
    ],
    pricing: { label: "Pricing", href: `${web}/en/pricing` },
    docs: { label: "Docs", href: "https://docs.olimpia.dev/en" },
    login: { label: "Log in", href: `${web}/en/login` },
    signup: { label: "Sign up", href: `${web}/en/signup` },
    tagline:
      "The Buenos Aires cloud: applications, databases, buckets and email, from the console or over MCP.",
    region: {
      city: "Buenos Aires, Argentina",
      title: "Buenos Aires, Argentina · more regions coming soon",
    },
    columns: [
      {
        label: "Product",
        links: [
          { label: "How it works", href: `${web}/en#pasos` },
          { label: "Platform", href: `${web}/en#plataforma` },
          { label: "Agents", href: `${web}/en#agentes` },
          { label: "High availability", href: `${web}/en#disponibilidad` },
          { label: "Pricing", href: `${web}/en/pricing` },
          { label: "Templates", href: `${web}/en/templates` },
          { label: "The Buenos Aires cloud", href: `${web}/en/buenos-aires` },
        ],
      },
      {
        label: "Resources",
        links: [
          { label: "Documentation", href: "https://docs.olimpia.dev/en" },
          { label: "Service status", href: "https://status.olimpia.dev" },
          { label: "FAQ", href: `${web}/en#preguntas` },
          { label: "Deploy with Claude Code", href: `${web}/en/claude-code` },
          { label: "Node.js and Next.js", href: `${web}/en/nodejs` },
          { label: "Python and Django", href: `${web}/en/python` },
          { label: "Laravel and PHP", href: `${web}/en/laravel` },
          { label: "Docker", href: `${web}/en/docker` },
          { label: "Managed Postgres", href: `${web}/en/postgres` },
          { label: "Managed Redis", href: `${web}/en/redis` },
          { label: "Migrate from Fly.io", href: `${web}/en/migrate-from-fly` },
          ...alternatives.map((name) => ({
            label: `${name} alternative`,
            href: `${web}/en/alternatives/${name.toLowerCase()}`,
          })),
          { label: "hola@olimpia.dev", href: "mailto:hola@olimpia.dev" },
        ],
      },
      {
        label: "Account",
        links: [
          { label: "Console", href: `${web}/en/login` },
          { label: "Sign up", href: `${web}/en/signup` },
          { label: "Terms of service", href: `${web}/en/terms` },
        ],
      },
    ],
  },
};

export const siteFor = (locale?: string) => sites[locale === "es" ? "es" : "en"];
