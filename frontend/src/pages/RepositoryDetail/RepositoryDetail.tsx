import { Link, useParams } from 'react-router-dom';
import { Card } from '@/components/ui/Card';

/**
 * The route of a repository address.
 *
 * This deployment serves no repository-detail operation, so this page has
 * nothing to show and fetches nothing: it used to render a detail that a
 * mock client fabricated for any address, which said a repository existed
 * when nobody had said so. The page now states what it does not have and
 * hands the person the catalog console, which is the surface where the
 * repositories of the account really live.
 */
const RepositoryDetail = () => {
  const { id } = useParams<{ id: string }>();

  return (
    <div className="p-6">
      <nav className="text-sm breadcrumbs mb-6" aria-label="Breadcrumb">
        <div className="flex items-center space-x-2 text-gray-500">
          <Link to="/" className="hover:text-gray-700">
            Home
          </Link>
          <span>›</span>
          <span className="text-gray-900 font-medium">Repositorio</span>
        </div>
      </nav>

      <Card className="p-6">
        <h1 className="text-xl font-semibold text-gray-900 mb-3">
          Detalle de repositorio no disponible
        </h1>
        <p className="text-gray-600 mb-2">
          Esta vista no tiene servicio detrás: la API de este despliegue no
          ofrece una operación de detalle de repositorio, así que aquí no se
          muestran datos de ningún repositorio.
        </p>
        {id && (
          <p className="text-gray-600 mb-2">
            La dirección solicitada fue{' '}
            <code className="rounded bg-gray-100 px-1 py-0.5 text-sm">
              {id}
            </code>
            , y una dirección no es una prueba de que el repositorio exista.
          </p>
        )}
        <p className="text-gray-600 mb-4">
          Los repositorios de la cuenta —nombre, formato, modalidad y canal—
          están en el catálogo de la consola.
        </p>
        <Link
          to="/console/repositories"
          className="inline-block rounded-md bg-blue-700 px-4 py-2 text-sm font-medium text-white hover:bg-blue-800 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-blue-500"
        >
          Abrir el catálogo de repositorios
        </Link>
      </Card>
    </div>
  );
};

export default RepositoryDetail;
